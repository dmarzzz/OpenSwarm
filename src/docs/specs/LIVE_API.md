# OpenSwarm Live API: `openswarm.events/1`

Status: draft 4.16, 2026-10-14. Live demo 2026-10-14 07:25Z: a real run followed by the Rust collector, served by the Rust
provider, shown in the viewer's provider mode, checked by the oracle. P1-P5, P7, G1 and the collector are proven on a real run on branch
`claude/live-producers` (2026-10-14 07:10Z): the missing-client case fails for the right reason, the 5-agent model run
passes, and the collector follows it live to the seal. The dev-path producer changes (P1-P5, P7, G1) are implemented on branch
`claude/live-producers`; this draft records their shapes as landed. Not implemented. Not yet reviewed by Codex. The page beside this file, `live-api.html`, is the
same spec with the architecture diagram. Earlier drafts are in this branch's history. Draft 4.17, 2026-10-17, adds the
world state record (OpenSwarm #8 A12): `GET /v1/runs/{rid}/state?at={n}`, the `world.state` kind, `live/state/` and
producer change W1 (§9.4).

## 1. Scope

One OpenSwarm host serves one read-only, versioned API for its runs: the plan before any VM boots, a live stream
while a run plays, and a complete download once it seals. Two services do it, one pair per host:

- the **collector** merges raw run records into time order, folds high-rate kinds, assigns the stream `seq`,
  and writes the ordered event log, row and snapshot to disk, plus three projections: the call bodies
  (`live/calls/`, §9.2), the world state record (`live/state/`, §9.4) and the performance samples (`live/perf/`,
  §9.1; the v2 files of [PERF_DATA.md](PERF_DATA.md) when A15 lands);
- the **provider** serves the API from what the collector wrote: the watch, the stream, event pages, call
  bodies, the world state at a move, performance samples and the bundle. The provider reads the built log only: every
  file it opens is `host.json` in the runs directory, the run directories' names, and under `<run>/live/` `row.json`,
  `cursor.json`, `stream.jsonl`, `snapshot.json`, `calls/<call>.json`, `calls/stopped.json`,
  `state/snapshots.jsonl`, `state/state.jsonl`, `perf/samples.jsonl` and `perf/summary.json`; for a sealed run's bundle, `<run>/archive/bundle.tar.zst` when the
  collector wrote one (§3.5), else `<run>/manifest.json` (its record digest table) and `<run>/bodies.jsonl` when the
  manifest lists it (the in-memory bundle's member, §9.2). The collector reads the call bodies from `<run>/bodies.jsonl`
  on a development run and from the gateway's byte copy `<run>/public/bodies.jsonl` on native (N4), never from the
  gateway's private record there.

The host is a live source, not a history server. Design for the best case: a scraper in the hub watches every run
and grabs its bundle at seal. The host keeps everything until it is torn down, so a scraper that missed something
can catch up.

**Not in scope:**
- **Fleets.** Indexing many hosts and serving users at scale is a hub's job, in a separate spec. §8 lists what a hub
  needs from a host.
- **Durability and history.** A run's data stays on its host's disk until the host is torn down, then it is
  gone. Browsing past runs and archiving them belong to the hub's scraper and a separate API. The operator's rule
  is to collect every bundle before teardown.

## 2. Rules

1. **Producers never wait.** The collector builds everything by reading files that producers already append. No
   producer gains a lock, a channel or a sync. The few new lines (§6) skip fsync, and a failed write never fails
   the producer.
2. **One reader.** Only the collector reads a run's records: it normalizes them into events and projects call
   bodies and performance samples into `live/`. Watchers talk only to the provider, which reads the built log only
   (§1 lists its files); a sealed run's bundle adds the manifest's digest table and the digested `bodies.jsonl`.
3. **Nothing flows back.** No route reaches a producer. Replays run in the client.
4. **Three sequences.** The edge numbers each agent's requests, the sequencer numbers the game, and the collector
   numbers the stream. Only the first two are truth; `seq` is a delivery cursor (§4.1).
5. **One clock per host.** Every `t` is stamped by a host process on the host's clock. Guests send their own
   clocks so that they can be checked, never so that they are believed (§4.2).
6. **Labels are claims.** Every event says which channel it came from, and therefore whether a host measured it or
   a guest claimed it. Only the Witness verdict says a run verified.
7. **Live first.** A client watches the live runs, then streams the one in focus. The host offers no history browsing.
8. **Live is optional.** Live watching is for active iteration. A run can turn it off (§3.5), and then nothing reads
   its records until it seals.

## 3. Routes

| route | returns |
|---|---|
| `GET /v1/host` | the host's identity, readiness and capacity (§3.1) |
| `GET /v1/watch?state=` | SSE: every run row matching `state`, then each change (§3.3) |
| `GET /v1/runs/{rid}` | one run row, plus its snapshot (§5.4). `?head=N` returns the snapshot at seq N; a test hook for conformance, served from the built log, never from live state |
| `GET /v1/runs/{rid}/plan` | the plan |
| `GET /v1/runs/{rid}/stream?snapshot=1` | SSE event stream (§4) |
| `GET /v1/runs/{rid}/events?since=` | NDJSON page of events, at most 5,000; `since=0` replays a run from the start |
| `GET /v1/runs/{rid}/bundle` | a sealed run as one file. With archiving on ([`ARCHIVE_CONTRACT.md` §3](ARCHIVE_CONTRACT.md#3-turning-it-on)), the archive bundle the collector wrote at the seal, `<run>/archive/bundle.tar.zst` (§3.5; its members are listed in [the run record](../reference/run-record.md#the-archive-bundle)), served as `application/zstd` with `ETag` the sha256 of the file, `Content-Length`, and `Range`, so a large download resumes. With archiving off, the in-memory ustar built here: `bundle.json` (`openswarm.bundle/1`: member names, sizes and sha256; missing expected members; the manifest's record digest table), `plan.json`, `stream.jsonl`, `row.json`, `snapshot.json`, and optionally `records/bodies.jsonl` (§9.2) when the manifest lists it and its bytes match the manifest's digest; its `ETag` is the run's `digest` and it carries no producer record (§9.3) |
| `GET /v1/runs/{rid}/calls/{call}` | one model call's exact request and reply bodies: the collector's `live/calls/<call>.json`, its `bodies.jsonl` line (§9.2) unchanged, as JSON, `200`. A `404` is a problem (§3.6) that also carries `error`: `"not recorded"` when the run has no `live/calls/` (the plan's `gateway.recordBodies` is not `true`, or the run sealed without a `bodies.jsonl`), or, with `why: "stopped: <reason>"`, when `live/calls/stopped.json` exists and the call has no file; `"not yet"` when the collector has written no file for that call yet. `400` unless `call` is canonical decimal (digits, no sign, no leading zero except `0`). Same host, CORS and read-only rules as every route; immutable once sealed |
| `GET /v1/runs/{rid}/state?at={n}` | the world's own state at move `n` (default: the newest), rebuilt from the collector's `live/state/` (§9.4): the last snapshot at or before `n` with the diffs after it applied. `200` exactly `{schema: "openswarm.state/1", rid, n, g, t, digest, state}`, the body the archiver's AR-16 route answers: `n` the move the answer resolved to (the last line applied), `g` and `t` that line's, `digest` `sha256:` over the canonical JSON of the `state` returned (never null; a state the scrub changed, §9.4, is digested as served). A `404` is a problem that also carries `error`: `"not recorded"` (the run has no `live/state/`: it records no world state, or its world keeps none), `"not yet"` (no snapshot at or before `n`), or `"gap"` with `why` (a diff between the snapshot and `n` was skipped, `world/state.jsonl` in [the run record](../reference/run-record.md#the-world-state-record); a skipped snapshot is no gap). `507 too-far` when more than 64 MiB lie between the snapshot and `n`; `400` unless `n` is canonical decimal. Immutable once sealed |
| `GET /v1/perf/samples?component=&metric=&experiment=&run=&agent=&path=&since=&limit=` | the performance samples (§9.1) of every run whose collector wrote `live/perf/`, as JSON `{"samples": [...], "truncated": bool}`: one row per measurement, the rows of each run's `live/perf/samples.jsonl`, exactly those of `scripts/perf/extract.py`, in run-id order and then record order. Every filter given must match; `since` is epoch ms against the row's `t`. `limit` defaults to 50,000; above 200,000 (or not a positive integer) is `400`, as is a `component` or `metric` not in the catalogue. `507` when a covered run is over the per-run sample cap, `503 busy` while another performance query runs (§9.1) |
| `GET /v1/perf/summary?by=experiment\|run\|agents\|agent&component=&metric=` | `scripts/perf/summarize.py`'s JSON document (`openswarm.perf-summary/1`) over the same samples (the other `samples` filters apply too): per component and metric, edge metrics also per path, `n`, `p50`, `p90`, `p95`, `p99`, `max`, `min`, `mean`, and the same per group of `by` (default `experiment`; `agent` groups by each sample's agent and needs `run=`, else `400`). Recomputed from the per-run `live/perf/samples.jsonl` of the runs covered, never merged from per-run percentiles, so it equals summarize.py over those rows. Percentiles are nearest-rank: the ⌈p/100·n⌉-th smallest sample |
| `GET /v1/perf/metrics` | the metric catalogue: per metric its `component`, `metric`, `unit`, `from` (the record it comes from) and `meaning`. The contract of the two routes above, shared by collector and provider (`METRICS` in `openswarm-collector`'s `perf.rs`) |

**Ids.** A run's `rid` is a ULID its host mints when the run is planned (`openswarm_record::rid` in `openswarm run`;
the host workflow's `mint_rid` for `run --on`), unique without coordination: two runs planned in the same millisecond
on two controllers differ in their 80 random bits. It is written in `plan.json` as `rid`, with the run directory's name
beside it as `sourceName`, and carried by every event envelope, the row, the snapshot, the manifest and the bundle; the
directory's name stays the row's `name`. A run recorded before rids were minted gets `imp-` plus the hex of its record
digest (§3.2) once its manifest (on native, its seal's file table) exists; a run from an older binary followed live keeps its directory's name as its rid.
The provider answers `/v1/runs/{rid}` for the rid and for the directory's name, so old runs and old links still load.

### 3.1 Host

`GET /v1/host` answers what someone would otherwise SSH in to check. The provider knows only `service`, `hostNow`
and `version` by itself; the rest comes from an operator-written `host.json` in the runs directory (the doctor can
write it), and a field the host cannot state is omitted, never guessed:

| field | meaning |
|---|---|
| `hostId`, `name`, `version`, `hostNow` | identity, service version, and the host clock for measuring skew |
| `profile` | `dev` or `native` |
| `securityAccepted` | the operator's statement, a boolean, that this host's security gates were accepted (false on a development profile); omitted when `host.json` does not state it as a boolean |
| `sandbox` | the sandbox kinds this host offers, an array of strings such as `["apple", "process"]`; omitted when `host.json` does not state it as an array of plain strings |
| `ready`, `checks` | the doctor's results as `{name, ok, detail}`, for example free disk below its floor |
| `images` | guest images as `{reference, digest, clients}`, so an image without nanocodex is visible before a run |
| `capacity` | CPUs, memory, free disk, VM slots and runs: total and used |
| `modelProviders` | which model providers (OpenAI, Anthropic, a proxy) have a key configured, yes or no. Never the key or its path. Named to avoid the serving `provider` |
| `service` | provider uptime, connected watchers, and `lagP50Ms` and `lagP95Ms`: delivery time minus the `appendedAt` of the collector batch that committed each event (its `cursor.json`), over the events delivered live in the last minute; `null` when nothing was delivered, never absent. Never measured from the event's `t`: an edge line is stamped at its request's start and written at its end, so `t` would charge the request's duration, and everything upstream of the collector, to delivery. The collector's own lag is in `live/metrics.jsonl` (§9.1) |
| `liveDefault` | whether new runs are watched live unless their spec says otherwise (§3.5) |
| `archiveIdle` | `true` when no archive work is pending for any run this provider can read: each run either archives nothing (its plan, or its `live/coverage.json` `archive.state: "off"`, says so) or has `archive/push.json` with the service's `notice` `202` or `409`, the upload confirmed ([`ARCHIVE_CONTRACT.md` §5.3](ARCHIVE_CONTRACT.md#53-push-a-run)). A run still playing, not yet packed, packed and not pushed, or whose push failed (the service's fallback pull is then the next step, which the host cannot see) makes it `false`; so does a native run before its collector ran, since its plan under `public/` is not the provider's to read. A run directory the provider cannot read (another native run's, owned by its own group) is not counted. Always present (#8 A13). On a native host the per-run provider is stopped before the export, so idleness between trials is read from each run's `push.json` in the export, not from `/v1/host` |

It never carries an IP address, a port, a user name or a file path.

### 3.2 Run rows

A row is at most about 500 bytes: `rid`, `name`, `state`, `rev`, `started`, `sealed`, `wallMs`, `world`, `client`,
`model`, `agents`, `acts`, `calls` and raw token usage as `tokensIn` and `tokensOut` (the gateway's `input_tokens` and
`output_tokens` summed over every settled or refused call; running totals, final once sealed), while live `phase`, `ready`,
`inFlight` and `leader`, and once finished `ok`, `closeReason` and the bundle `digest`. The digest is `sha256:<hex>` over
the run's manifest file table encoded as one `<name>\t<sha256>\n` line per record, sorted bytewise by name, using
the manifest's own `sha256:<hex>` strings; computed before the seal, it excludes the sealed record itself, so a
bundle can contain `run.sealed` and still be verified against it. A native run has no `manifest.json`: its table is
the `files` of `public/seal.json`, which the controller writes over the other `public/` files at the seal (N2), so the
same rule gives one digest wherever a copy of `public/` is collected; a seal without a table, or one the strict parser
refuses, gives a null digest. Every row carries `live`
(§3.5). That is enough for a table of finished runs without opening any bundle. `state` goes `planned` →
`booting` → `live` → `sealing` → `sealed` or `failed`. `rev` rises with every change, and a row never changes once
sealed.

### 3.3 Watch

`GET /v1/watch?state=live,booting` first sends every matching row, then each change as it happens. A live run's row
changes at most once a second, so the watch is the one-row-per-second overview of the host. A scraper that
reconnects watches `state=sealed,failed` too: the first rows it gets are every finished run still on the host,
which is how it finds anything it missed.

- `event: row`: the whole row. A client replaces its copy, unless it already holds a higher `rev`.
- `event: left`: the row no longer matches the filter, for example a sealed run on a live-only watch.
- A reconnect simply starts over with the current rows. With a host's handful of runs that costs nothing, and it
  needs no watermark or changelog.

### 3.4 Use

- **A viewer:** watch `state=planned,booting,live,sealing` for the overview; on focus, open that run's stream with
  `snapshot=1`.
- **A scraper (the hub):** watch every state; stream each live run; at `sealed`, `GET /bundle` and check its digest. After a
  drop, page `events?since=` from its last seq, and fetch the bundle of any finished run it has not stored.

### 3.5 Live off

A run sets `live = false` in its spec (`[observe] live = false`) when nobody is iterating on it: an overnight run,
or one kept for maximum reproducibility. The host's default is a `/v1/host` field, `liveDefault`.

- **The run says so.** `run.plan` and every row carry `live: false`, so a viewer or hub shows it as running dark,
  not as broken.
- **Nothing reads it while it runs.** The collector does not tail that run's records. The row shows only `state`,
  from the orchestrator, with no live summary. `/stream` answers `409 live-off`, and `/runs/{rid}` returns the row
  with no snapshot.
- **Producers are unchanged.** They write the same records either way, so the record, the replay and the bundle are
  identical with live on or off. Turning live off removes the reader's CPU and disk reads from the host, which only
  ever affected timings, never the replay.
- **Collect at the end.** At seal the collector builds the run's event log in one pass, then, with archiving on,
  the archive bundle. Then `events?since=0` and `/bundle` work exactly as for a live run. Grab them before the host
  spins down.

**The archive bundle.** With `[archive] enabled = true` the collector writes `<run>/archive/bundle.tar.zst` once
the run is sealed and its row, snapshot and projections are final, which is after the replay check and the stop
proofs (the manifest), so nothing of it runs while the run plays. A run that failed or never sealed gets one too,
labelled `partial` with its first failure, packed after its controller ended (#8 A13). Among its members is `provenance.json`
(`openswarm.provenance/1`, #8 A5): what the run ran on, from the record's own documents. Its members, format,
`provenance.json` and `bundle.json` are owned by
[the run record](../reference/run-record.md#the-archive-bundle), and how it leaves the host by
[`ARCHIVE_CONTRACT.md`](ARCHIVE_CONTRACT.md).

### 3.6 Shared rules

- JSON, NDJSON or SSE; gzip or brotli when the server has them (the Rust provider ships none today). Errors are
  `application/problem+json`. Header names compare case-insensitively, as HTTP requires.
- Every read under a sealed or failed run is immutable and says so (`Cache-Control: immutable`). A `sealing` run and
  a `404` never do. `failed` is final like `sealed`.
- The version is in the path. Before a supported release, the owner-authorized 2026-10-14
  removal of token-cost calculation intentionally removes `usd`, `usdReserved` and dollar
  snapshot/run-row totals from the experimental v1 contract. Clients must omit those
  displays, not substitute zero. After the supported release, v1 changes only add fields;
  removal requires a new API version or the documented 90-day Sunset transition.
- Build and deploy events enter through the operator's unix socket `collector.sock` (0600), never over HTTP.

## 4. Stream

- **Framing.** Each message is `id: <seq>`, `event: <kind>` and `data: <json>`, flushed in 50 ms batches, with a
  comment every 15 s to keep the connection alive.
- **First message.** `hello {schema: "openswarm.events/1", rid, head, retained: {from, to}}`. The schema name appears
  here and in the first line of each NDJSON page, never on individual events. With `snapshot=1`, a
  `snapshot` follows at once.
- **Resume.** A client reconnects with `Last-Event-ID: <seq>`. If that seq is retained, the stream continues from
  the next one, with nothing lost or repeated, and no `snapshot` is sent even with `snapshot=1`, because the client
  already holds the state. If it is not retained, the client gets a `snapshot` at head, then live. A client with no
  id and no `snapshot=1` starts after the head.
- **Slow clients.** A client that falls behind its 4,096-event queue gets `gap {fromSeq, toSeq}`, then a
  `snapshot`. Nothing is dropped silently.
- **Folding.** The stream stays under 250 events/s per run however large the swarm. Three kinds fold when they run
  hot, each into counts per agent per 250 ms window of source time:

| kind | passes through up to | above that |
|---|---|---|
| `world.act` | the first 100 of each 250 ms window | `world.acts {agents: {agent: {verb: n}}, folded}` for the remainder, describing the whole window |
| `edge.request` | the first 50 of each 1 s window | `edge.rate {agents: {agent: {req, p95Ms}}, folded}` for the remainder, describing the whole window |
| world score updates | never passed through | `world.standings`, the full table, at most 4 Hz, only on change |
| world state record lines | never passed through | `world.state`, the state at the newest move, at most 1 Hz, only on change (§9.4) |

- **Order of built logs.** The collector merges the raw files by source time before assigning `seq`. A line with no
  time of its own takes it from a sibling record, such as the matching guest timing fact. Failing that, it takes
  the previous line's time from the same file. Ties keep file order within a file, and across files follow a fixed
  source order: plan, services, timings, facts, inputs, events, state, stats, access, spend, calls. A line timed before the run's anchor
  (the plan's `atMs`, else the world's clock epoch) is clamped to the anchor, so `run.plan` is always seq 1. Live,
  a record written at a request's end but stamped with its start (an edge access line for a slow request) arrives
  after later-stamped lines, so `t` does not always rise with `seq` while a run is live. A log built while following
  keeps that order forever, because `seq` is a resume cursor and never changes once assigned. Only a log built after
  the fact (an imported or live-off run) is fully time-ordered. Today's `timings.jsonl` has no times at all, so the sibling rule is needed until change P2.
- **Built logs.** Under `<run>/live/` (0700, every file 0600, JSON documents replaced atomically): `stream.jsonl`,
  `cursor.json`, `metrics.jsonl`, `row.json`, `snapshot.json`; `calls/` (one `<call>.json` per `bodies.jsonl` line
  and `stopped.json`, only when the plan records bodies, §9.2); `state/` (`state.jsonl` and `snapshots.jsonl`, only
  when the run has a world state record, §9.4); `perf/` (`samples.jsonl` and `summary.json`, §9.1). The projections
  are not events: nothing of them enters the stream (the world state reaches it only as the folded `world.state`).
- **Restarts.** The collector keeps its built log in its own file on the host, so every `seq` survives a restart of
  either service. An imported run's log is built on its first request, which answers `202` with `Retry-After` while
  it builds.

### 4.1 Three sequences

| tier | field | assigned by | orders | truth? |
|---|---|---|---|---|
| agent | `req`, e.g. `agent-3-9` | the edge, at the first byte of each request | one agent's requests | for that agent's requests, yes |
| world | `n` on events, `seq` on inputs | the sequencer | the game: every accepted action and its effects | yes; this is the order replay reproduces |
| run | `seq` | the collector | delivery of the merged stream | no, transport only |

Every event carries its source's own numbers unchanged, as `src`, keyed by the source's own field names: the
world's `n`, an input's `seq`, the agent's `req`, a receipt's `sequence`. `src` also names the record file, and the
line in it when no number does (§5.1), so every event points at one record line. An episode's `n` is the guest runner's
own count, so it is a guest claim, not a sequence. A client resumes by `seq`, reasons about the game by the
world's `n`, and reasons about one agent by its `req`. Two collectors building the
same run may differ in `seq` only between events from independent sources; within one source, their order always
matches. The edge assigns agent numbers, so an agent cannot forge or reorder its own count.

### 4.2 One clock per host

Guests have clocks, but no network and no time sync, so a guest clock is seeded at boot, drifts, and can be set
by root in the guest. The rules:

- **The host stamps arrival.** Every `t` is the host's clock at the moment a host process received or produced the
  line: the facts socket for guest facts, the sequencer for world events (a monotonic clock plus the wall-clock
  offset it recorded at start), the gateway and the edge for their own logs.
- **Guests send durations and their own clocks, required.** Every guest fact carries `up` (the guest's uptime in
  ms, a monotonic clock root cannot turn back) and `guestT` (the guest's wall clock). The facts stream's version
  header `{"k":"facts","v":2}` is not a fact and stays byte-identical; the host's reader recognises it only in
  that form. A line the host's reader rejects is recorded as a host probe `{name: "facts", ok: false, origin: host}`. A fact missing either is
  kept, and fails the `clock` probe for that agent with `fact without up/guestT`, once per run. Dropping it would
  lose boot and ready facts and fail the run for an old guest image. Durations such as boot or episode times are
  reported from `up`.
- **The collector checks them.** Per guest, `t - guestT` must stay at one offset plus slow drift, `up` must grow at
  the host's rate since the VM started, and `up` must never go backwards. A violation is a `probe {name: "clock",
  ok: false, detail}` on the stream, labelled `host`, written into the run's record, never a reason to stop the run.
  This catches clock jumps, backdated and replayed facts. A careful adversary who keeps a consistent fake clock from
  boot passes, which is why the host stamp is the time of record.
- **Across hosts,** the hub compares clocks through each host's `hostNow`.

## 5. Events

### 5.1 Envelope

| field | meaning |
|---|---|
| `seq` | position in the run's stream: from 1, gapless, stable across restarts |
| `kind` | from §5.3 |
| `rid`, `host` | the run and the host's name. The run's human name is on the row, not on events |
| `t` | unix ms on the host's clock, stamped at arrival (§4.2). World kinds carry the sequencer's clock |
| `g` | game ms since the world opened, on world kinds |
| `src` | on every event, the pointer to the record line it came from. `file`: the record, relative to the run directory, never a host path (`public/...` on native; `config.json` for a synthesized plan). Then the source's own numbers, unchanged: the world's `n`, an input's `seq`, the agent's `req` (one spelling, `agent-N-K`, SPEC §3.2, on `edge.request`, `model.call` and the `world.act` the request caused; the edge echoes it to the guest as the `OpenSwarm-Request-Id` response header, so a guest-side observation joins too; an exchange the edge never answered has none), the gateway's `call`, a lifecycle receipt's `seq` as `sequence` (§4.1). `line`: the 1-based line in `file` (every physical line counted; 1 for a whole document such as `final.json` or the seal), present only when none of `n`, `seq` or `sequence` names the line; `req` and `call` each link one request or call across files and name no line (a native `public/calls.jsonl` holds both the dispatched and the settled or refused line of one call, so a `model.call` always carries `line`). A derived event carries the `src` of the event that caused it: `run.phase` its cause's, the collector's `clock` probe its fact's, `world.acts` and `edge.rate` the last folded event's, `world.standings` the last score's, `world.state` the last state line's that changed the state (its `file` and move `n`). `src` is never omitted |
| `up`, `guestT` | on guest facts: the guest's uptime and wall clock, for checking, never for ordering (§4.2) |
| `via` | the channel it arrived on (§5.2) |
| `claimed_origin` | `host` or `guest`, decided by `via`. It is a claim, not a proof |
| `agent`, `slot` | on agent events. `agent-N` everywhere; the slot is the identity, never a guest's report |

No event carries a secret, an endpoint, a port or a request body. Free text is capped at 256 bytes. Clients ignore
fields and kinds they do not know.

### 5.2 `claimed_origin` comes from the channel

| `via` | carries | `claimed_origin` |
|---|---|---|
| `facts-socket` | guest probes, boot and ready times, episode stats, `done`, log lines | `guest` |
| `world-relay` | world events from a native live world guest | `guest` |
| `inputs` | an agent's actions: the body | `guest` (the slot and seq are the host's) |
| `events` | world events from a dev world program the operator runs | `host` |
| `timings:host`, `lifecycle`, `services` | host-measured timings, VM states, service transitions | `host` |
| `facts-socket` line with `"origin":"host"` | the host-written `clock` probe; a guest cannot send `origin`, the strict reader refuses unknown keys | `host` |
| `spend`, `access` | model calls, edge requests | `host` |
| `operator` | build and deploy | `host` |

`host` means a host process measured it, not that it is true. On dev every host process runs as one user, so the
separation is convention. On native it is enforced, one user per role. A watcher trusts the collector to label
honestly until producers sign their records (OpenSwarm issue #3).

### 5.3 Kinds

| kind | fields | source today |
|---|---|---|
| `run.plan` | `rid` and `sourceName` (the run id and the directory's name; the plan's `rid` appears on the event as `x_rid`, equal to the envelope's), `live`, spec, world `{name, seed, durationS, channels}` (native: no `channels`) and `state` `{every, maxBytes}` when the run records world state, agents `[{agent, slot, client, model, policy}]`, services by name, sandbox, image `{reference, digest}`, gateway `{mode, models, rpm}`, `concurrent` (other runs live at start) and `hostLoad` (CPU and memory in use). **First, before any VM starts**. A plan built by the collector from `config.json`, `gateway.json` and the spec, for a record with no `plan.json`, carries `synthesized: true`. The event flattens the plan into the envelope, so a plan key that collides with an envelope key is prefixed `x_` (`x_host`); `schema` stays. `GET /plan` and the snapshot's `plan` are the plan exactly as written | dev: new `plan.json` (P1). Native: new `public/plan.json` (N2) |
| `run.phase` | `plan`, `boot`, `ready`, `open`, `play`, `closing`, `replay`, `sealed` or `failed`, plus `why` when failed | derived by the collector |
| `svc.state` | svc, `up`, `exited` or `failed`, exit code. When `services.jsonl` exists it is the only source; the manifest's stops fill in only for records without it | P3; native unit state |
| `probe` | name, ok, detail (only when failed); agent probes add `agent`, host probes add `svc`. The collector's own `clock` probe (§4.2) carries `agent` and is labelled `host` | facts, receipts, the collector |
| `vm.state` | `registered`, `starting`, `booted`, `ready`, `running`, `stopping`, `stopped` or `failed`, plus native warm states as they are; ms, why. Exactly one event per transition a record shows, so the dev path yields `starting`, `booted`, `ready`, `running`, `stopped` | dev timings + P2; native N1 |
| `agent.episode` | n, `started` or `ended`, ms, why. The dev path records the runner start/end pair as n=1; `ms` is the runner's own (`ended`: its wall time). A dev `ended` folds every P4 `episode` fact the runner's launches wrote before it: `exit` (the last launch's exit code, integer, or null when it was signalled), `signal` (the last launch's, when signalled), `episodes` (launches), `durationMs` (summed launch time, ms), `cpuUs` (summed cgroup CPU time, microseconds, the guest's `cpu_usec`), `memoryPeakBytes` (the highest launch cgroup memory peak, bytes, the guest's `peak_mem_bytes`) and `oomKills` (summed); an `ended` with no episode fact before it carries none of these. Docker's end adds `scope: "runner"`, `episodes`, summed episode `ms`, summed `stdoutBytes` and `stderrBytes`, any-episode `truncated`, latest `exit` or `signal` and `agentProcs`, and `resourceScope: "container"`; it does not claim per-episode CPU or memory measurements (no `cpuUs`, no `memoryPeakBytes`) | native receipts; dev runner (P4); Docker prototype summary |
| `agent.episode.result` | Docker prototype's individual completed launch: n, launch, state, optional exit or signal, ms, stdoutBytes, stderrBytes, truncated, agentProcs, `resourceScope: "container"`. Every result survives on the event stream, including intermediate failures; it is not a second runner start/end pair. It carries the guest fact's `up`, `guestT` and guest origin label. Clients that do not recognize this additive kind ignore it | `prototype-episode` facts |
| `agent.done` | why | facts |
| `agent.survivors` | n | facts; on native the `survivors` receipt arrives well after `done`, so it is its own event |
| `world.open` | task, durationS, budget, channels, params | events |
| `world.act` | n, verb, ok, why; a ≤96-byte preview on dev only | inputs; native N3 |
| `world.msg` | from, to (an array of recipient agents), public (true for a broadcast), chars | events |
| `world.round`, `world.post` | n, move · type, move | events |
| `world.standings` | the full ranks table | folded from score events |
| `world.state` | `n` (also as `src.n`), `state` (the world's own state at move `n`, scrubbed like any copied value, present while it is at most 16 KiB of compact JSON), `stateBytes` (its size when larger), `digest` (the snapshot's, when no diff came after it), `gap` (why there is no state: a skipped diff, until the next snapshot; a skipped snapshot changes nothing) | folded from `world/state.jsonl` (native `public/world/state.jsonl`), at most 1 Hz (§9.4) |
| `world.stats` | actS, reqS, actP95Ms, lagP95Ms, waiters | `stats.jsonl`, 0.5 Hz |
| `world.closed` | reason, g, unit, scale, scores, ranks, acts, refused | `final.json` |
| `model.call` | call, model, `dispatched`, `settled` or `refused`; status, tokens in and out, cached, ms | `spend.jsonl`; dispatched is new (P5, N4) |
| `edge.request` | path, status, ms; model calls excluded | `access.jsonl` |
| `run.sealed` | ok, phase, why, closeReason, wallMs, verdict `{match, by: witness or host-replay}`, `overlapped` (every run that shared the host), `digest` | manifest, replay, Witness. `run.phase sealed` always precedes it |
| `build.step`, `build.message`, `deploy.step` | name, state, ok, level, text; `host` only, no `rid` | `collector.sock` |

Six rules keep clients simple:
1. **States only move forward.** `failed` is sticky. Cleanup states may follow it, and the VM stays failed.
2. **A client that never ran fails.** It is `vm.state failed` with a reason, never a clean exit. The first local
   run on 2026-10-14 reported ok with 0 of 5 agents acting.
3. **`dispatched` is the in-flight signal.** It makes "in flight" observed instead of guessed. A mock call settles
   with no `dispatched` before it.
4. **A settle's time is its finish.** `t` for `settled` is the request's arrival plus its duration.
5. **Scores are provisional until the verdict.** A UI shows them that way until `run.sealed` carries one.
6. **Overlap is recorded, not prevented.** Runs that share a host can skew each other's timings, but never their
   replay. `concurrent`, `hostLoad` and `overlapped` let a scientist see when a comparison is confounded.

### 5.4 Snapshot

The viewer's reducer defines the snapshot. Reducing events 1 to head gives exactly the snapshot, which is a test.
It holds:
- the plan and the phase;
- per service, up or exited;
- the world: state, open time, `g`, round, standings, close reason, and `worldState`, the last `world.state` event's
  fields (`n`, `state`, `digest`, `stateBytes`, `gap`), present once one arrived;
- per agent: slot, VM state, start/boot/ready ms, probe tallies, episode, acts, calls, in flight, tokens,
  score, rank, done;
- totals, the final result, and the verdict;
- the last 60 events, for a ticker.

## 6. Producer changes

None adds work to the sequencer's per-event path. P6 was dropped in an earlier draft, so the numbers skip it.
The collector preserves raw token reservations and strips `local/` from agent names. Monetary fields are no longer emitted or aggregated.

| # | change | where |
|---|---|---|
| P1 | `plan.json` (`schema: openswarm.plan/1`, with `atMs`, `live`, `concurrent`, `hostLoad.load1`) written atomically before the first VM start: slots, no endpoints or ports | `bin/openswarm/src/run.rs`, after `provider.prepare` |
| P2 | `atMs` (last key) on every timings line; `starting` (before the permit) and `stopped` (after a proven stop) lines; the run's own phases as host lines without an agent, `{source: host, phase, ms, atMs}`: `open` (last guest ready to the world's open), `close` (the close decision to every started agent done or stopped, once, only for a run that opened), `replay` (the replay), `seal` (building the manifest: binary digests, provenance, git), then `{source: host, phase: record, atMs, bytes, files}` (the regular files the seal digests, before this line). `timings.jsonl` is digested, so `seal` and `record` come before the digest and the digest-and-publish step itself is not timed | `run.rs` |
| P3 | `services.jsonl`: `{svc, state: up\|exited\|failed, pid?, code?, atMs}`, one `up` and one end line per service; a SIGKILLed service ends `failed` | `run.rs` |
| P4 | guest: a missing client, a failed exec (learned from the close-on-exec ready pipe, never from the client's output) or a first episode with no connection ends the runner non-zero with the cause in `done.why`; host: a ready agent whose `done` is not `runner exited 0` fails the run in phase `agent`, except agents the endgame stopped | `guest/swarm-init/src/episode.rs`, `guest/swarm/src/rehearsal.rs`, `run.rs`, `openswarm-sandbox/src/process.rs` |
| P5 | `calls.jsonl`: `{at_ms (the ledger's admission time, = spend.jsonl's), t, agent, request, call (the ledger's call number, = spend.jsonl's), model, phase: dispatched, est_in, est_out}`, written after admission and before the upstream send through a bounded queue to a writer thread; none for mock or refused calls | gateway `server.rs` |
| P8 | the seal's file table skips `live/` and `collector.log`, which the collector owns and rewrites after the seal, so the manifest and the run digest cover producer records only | `record/publish.rs` run_files |
| P7 | the world feed's index is chunked (64 Ki offsets per chunk, the newest 32 kept, a checkpoint every 1 Ki events); reads run off the tokio workers | world `log.rs` (`Feed`), `observer.rs` |
| N1 | `public/lifecycle.jsonl`: one line per receipt as it commits, with the helper's wall clock, the recipe's participant and the fact without guest text (receipts themselves unchanged), through a bounded writer thread | lifecycle `store.rs` |
| N2 | `public/plan.json` without secrets, sockets or caps, with `sourceName`, before START; `public/seal.json` (`openswarm.seal/1`: outcome, wall time, the Witness verdict, `files`, the digest table of the other `public/` files (§3.2), and the run's provenance gathered after every guest stopped) last | controller `run` |
| N3 | the world server writes `events.jsonl`, `stats.jsonl` and `final.json` under `public/world/` on native, byte for byte what the development run writes at its root (no second copy: the Witness's journal is the record); the Witness writes `public/world/actions.jsonl` at seal, every input without its body | world `run_native`, Witness `seal` |
| N4 | `public/calls.jsonl`: the `dispatched` lines and every settled or refused call after its reply (`phase`), through the gateway's bounded writer thread, never the ledger; `public/bodies.jsonl`, for a run that records bodies and archives (§9.2): each line the bodies writer thread appended to the private `bodies.jsonl`, appended next by the same thread, byte for byte; `public/access.jsonl`: the edge's access lines from its batch writer | gateway `server.rs` and `ledger.rs`, edge `write_access` |
| N5 | two registered roles: `openswarm-collector` (uid 2007) reads `public/` only and writes `live/` group-readable (`collector --group-readable`); `openswarm-provider` (uid 2008) serves `live/` on a unix socket. Both optional in a registration; `bootstrap.sh` creates the accounts, the host workflow starts the collector `--final` after the controller exits, completed or not (#8 A13) and exports `public/` and `live/` | `register.rs`, `oswhost/workflow.py` |
| W1 | `world/state.jsonl` (native `public/world/state.jsonl`, beside N3's files): the world state record, snapshots and diffs keyed by move, when the run records world state ([the run record](../reference/run-record.md#the-world-state-record)). The engine's thread only queues each answer (bounded, a full queue skips the line); a writer thread digests, encodes and appends | world `state.rs`, engine `world_state`, SDK `state()`/`diff()` |
| G1 | every guest fact carries `up` and `guestT` (whole numbers; null refused); the host keeps them in `facts.jsonl` and writes `{k: probe, name: clock, ok: false, origin: host}` once per agent for a fact without them | `guest/swarm-init/src/main.rs`, and the native helper's fact relay |

On dev the collector reads `events.jsonl` directly, not the world's own feed, whose readers take the lock the engine
writes under. On native it opens nothing outside `public/`: a `public/` directory beside a run selects the native
layout, `public/seal.json` takes `manifest.json`'s place as the seal, and `live/coverage.json` lists every source the
layout expects with what was read or that it was missing (`src/docs/reference/run-record.md`). Phase 0 publishes at
least at the seal and builds `live/` with `collector --once`; live following on native is Round 1 (OpenSwarm #8
A15).

## 7. Safety

- **Read-only.** No route reaches a producer.
- **No secrets, endpoints or ports.** On a `process` sandbox an edge port is an agent's identity, so even the plan
  names services only.
- **Never the observer role.** On native that role receives the Witness's private input and event bytes. The
  collector runs as its own role and reads only `public/`. The provider, the only part a watcher can reach, reads
  only the collector's built log, so a bug in request handling cannot reach producer records.
- **Browsers cannot reach the run.** The provider binds loopback (dev) or a unix socket (native), checks `Host`
  against DNS rebinding, sends no CORS, and holds no replay state. Remote watchers use `ssh -L`. The viewer's
  tap (`osviz serve`) checks `Host` and `Origin` against name and port pairs: loopback names at its own port pass,
  and a forward that listens on another port is named with `--allow-host NAME:PORT` (`ssh -L 9000:127.0.0.1:8787`
  needs `--allow-host localhost:9000`); the carried copy's `src/viewer/tap/osviz.py` owns the rules.
- **Guest text is text.** Previews, probe details and log lines are rendered as text, never as HTML.

## 8. What a hub needs from a host

Everything here is already met by §3. This section is the checklist a scraper is built against.

- **A stable identity.** `GET /v1/host` gives a `hostId`, plus `hostNow` so the hub can measure clock skew.
- **Ids that never collide.** Run ids are ULIDs, so many hosts' runs merge without coordination.
- **A follow without polling.** The watch sends current rows, then changes, each with a rising `rev`.
- **The hub's own transport.** The host serves loopback or a unix socket only. How a hub reaches it is the hub's
  choice.
- **A complete copy of every run.** The watch finds finished runs, and each sealed row carries its bundle digest,
  so a scraper skips what it has. `/bundle` is immutable, its `ETag` is the digest, and `Range` resumes a large
  download. Storing bundles is the hub's job, and teardown waits until they are collected.
- **Dark runs are expected.** A run with `live: false` shows only its state until it seals, then collects like any
  other.
- **Runs that span hosts** need one coordinating host per run, merging its peers' events. That is designed with
  roadmap R8.

## 9. Budgets and tests

| budget | value |
|---|---|
| record to browser, 50 agents | p50 ≤ 50 ms, p95 ≤ 150 ms. Collector: a 20 ms poll and a 25 ms merge hold, measured p50 38 ms, p95 51–52 ms, max 124–440 ms over 4 runs (6 agents, 2026-10-14: hold 100 + poll 50 gave p50 127 ms, p95 155 ms over 16 runs, the whole budget before the provider's 50 ms batch; the hold orders lines written within it of their `t`, which for the record's late-written kinds is p99 of short edge requests, 31 ms) |
| stream rate | ≤ 250 events/s per run |
| collector + provider CPU | ≤ 1 core at the 200-agent echo design point, run `nice`d |
| run slowdown | ≤ 2% on the 200-agent echo bench with 4 watchers |

The 200-agent echo world emits about 620,000 events/s. The Python reference may fail that bench. The Rust service
must not.

**Tests:**
1. **Golden.** A recorded run gives checked-in kind counts.
2. **Snapshot.** Reducing events 1 to head equals the snapshot.
3. **Resume.** Random disconnects equal one unbroken stream.
4. **Restart.** Killing the collector or the provider keeps every `seq`.
5. **Overhead.** The bench stays within budget.
6. **Redaction.** No key, tag, endpoint, port or body bytes appear in any stream, bundle or host response, except
   the call bodies a run records on purpose (§9.2), and even those never carry a header or the key.
7. **Bundle.** A bundle's manifest digests match its files, and its events equal the stream from `since=0`.
8. **Live off.** The same seed and inputs with live on and off give byte-identical records and bundles, apart
   from timings.
9. **Clock.** A guest that sets its clock mid-run, or replays an old fact, produces a failed `clock` probe; an
   honest guest never does.

### 9.1 Performance records

Every latency a run has is in its records already, measured where it happens; none adds work to the sequencer's
per-event path:

| latency | where |
|---|---|
| VM start, boot, ready | `timings.jsonl`: host `start` ms, guest `boot` ms, host `ready` ms (from `starting`) |
| VM start sub-phases | `timings.jsonl` host lines before each `start`, same shape, `atMs` each step's end, `ms` from the previous step (the first from the start permit), summing to `start` ms: `start.run` (`apple`: `container run --detach` returned, the VM exists and its guest is booting; `firecracker`: the jailer spawned; includes the wait for the provider's own start slot), `start.verify` (`apple`: `container inspect` matched the image, network, relay and socket; `firecracker`: read back as Firecracker in its jail), `start.facts` (the facts reader handed over; it connects in the background). `docker`, `process` and a firecracker restore write none. After `start`, host `facts.first`: ms from `start`'s end until the first parsed fact arrived, which is the guest's version header (the socket connect plus that header, not its boot). Once per run, an agentless host `image`: `prepare` (host checks, image inspect, a pull if remote), before any permit |
| edge request | `access.jsonl` `ms` |
| model round trip | `spend.jsonl` `ms` |
| admission (reserved to dispatched) | `calls.jsonl` `t − at_ms` |
| world act p50/p95, loop lag | `stats.jsonl` `actP50Ms`, `actP95Ms`, `loopLagP95Ms`, `loopLagMaxMs` |
| open, close, replay, seal, record size | `timings.jsonl` host lines without an agent (P2) |
| collector lag | `live/metrics.jsonl`, one line per batch after its cursor: `{appendedAt, seqFrom, seqTo, lines, bytes, catchUp, lagMs: {p50, max}}`; `appendedAt − t` only for kinds whose `t` is when the record line was written (guest facts, host timings, world events and stats, settled `model.call`, `svc.state`, a written plan), never `edge.request` nor the `vm.state stopped` and `svc.state exited` the seal derives from the manifest; null when a batch has none. The lag means something only while the collector follows a run live: a batch whose newest such line is older than 60 s at its append (a catch-up after a restart, a `--once` rebuild of a finished run) says `catchUp: true` with `lagMs` null. A failed write is logged and never stops the collector; a restart drops a torn last line. `cursor.json` carries the last `appendedAt` |
| delivery lag | `GET /v1/host` `service.lagP50Ms`, `lagP95Ms` (§3.1) |

The collector extracts these records into `<run>/live/perf/`, and the provider serves them, so Grafana, a viewer
and a report read latencies from one place instead of from files: `/v1/perf/samples`, `/v1/perf/summary` and
`/v1/perf/metrics` (§3). `samples.jsonl` holds the run's rows of `scripts/perf/extract.py` (matrix tags from the
`matrix-*.json` beside the run included), which stays the reference implementation (a conformance test compares
the two exactly); `summary.json` is summarize.py's document over them `by: "run"`, plus `base`, `sealed`,
`samples`, `skippedLines` and `overflow`. The metric catalogue `/v1/perf/metrics` (`METRICS` in the collector's
`perf.rs`, the table in `scripts/perf/README.md`) is the contract: every sample's component and metric is in it,
with its unit, source and meaning. The collector reads each JSONL record line by line up to 1 GiB, skipping a torn
last line, and builds again only when a file it reads changed (inode, mtime or length of each, and of the matrix
files): a live run at most every 5 s or 20 times its last build's duration, a sealed run once (the key is kept in
`perf/.sources.json`, so a restart does not rebuild it). A run with more than 5,000,000 samples writes none and
says `overflow`. A matrix entry written after a run's collector exited reaches its rows on the next
`openswarm collector --once`. The provider reads only `live/perf/`, again only when one of its two files changed;
its cache holds at most 2,000,000 samples across runs, beyond that the least recently used runs are dropped and
read again on demand. Every query that covers an `overflow` run (or one whose file has more than 5,000,000 rows)
is refused with `507 too-many-samples` (logged); filter it out with `run=` or `experiment=`. One performance query runs at a time; one that waits more than 10 s for its turn
gets `503 busy` with `Retry-After: 1`. A reply covering only finished runs may be cached for 60 s
(`Cache-Control: max-age=60`); one that includes a live run is `no-store`.

The next version of these files is [PERF_DATA.md](PERF_DATA.md) (`openswarm.perf/2`, OpenSwarm #8 A14): samples v2
keyed `(rid, ev, row)`, and beside them `observations.jsonl`, `entities.json`, `spans.jsonl`, `coverage.json` and the
`benchmark/` files, each a bundle member. It is a draft until the performance work signs off; the collector and
provider implement it in A15, and this section describes what runs today.

### 9.2 Call bodies

So a person can read the exact prompt and reply of every model call, the gateway can record them in the run
directory's `bodies.jsonl`. The spec turns it on with `[gateway] record_bodies = true`; unset, `openswarm run` records
them on the development profile and not on native. The plan says which (`gateway.recordBodies`), and the gateway
receives the resolved flag in `gateway.json` (`record_bodies`). Off, no file is written.

One JSON line per admitted call, once it settles, in this key order:

```json
{"call": 7, "request": "<request id>", "agent": "local/agent-1", "model": "gpt-5", "route": "/v1/responses",
 "t": 1760000000000, "requestBody": {...}, "responseBody": {...}, "status": 200,
 "truncated": {"request": false, "response": false}}
```

- `call` and `t` are the call's ledger number and admission time (ms), the same as `calls.jsonl`'s `call` and `at_ms`
  and `spend.jsonl`'s `call` and `at_ms`, so the three files join.
- `requestBody` is the JSON body as sent upstream, after the gateway's policy rewrite. `responseBody` is the JSON body
  received; for a streamed reply, the concatenated SSE text as one string; `null` when no body came back (a timeout,
  a connect or transport failure, with `status` 504 or 502). An upstream error body is recorded as received.
- Each side keeps at most 1 MiB of its body bytes (`bodies::MAX_SIDE`). Past it, a JSON body becomes a string of its
  first 1 MiB, a streamed reply's text is cut at 1 MiB, and that side's `truncated` flag is set. A streamed reply is
  teed as it passes: the gateway never holds more than the cap (plus a key's length) and never delays the agent's
  stream; the line is written after the stream ends.
- No header is ever recorded. The provider key is redacted from each side before the cut, any tail of a cut side
  that begins the key (4 bytes or more) is dropped, and the whole line is redacted again. A request refused before
  admission (no call number, nothing sent upstream) has no line, nor does a call cancelled by a shutdown.
- The ledger's sibling writer appends it (`O_APPEND`, no-follow, `0600`), flushes each line and syncs before the
  ledger's seal. At open, a torn last line (no newline) is cut back to the last newline.
- **A debugging record, not accounting.** A bodies problem never fails the ledger, admission, settlement or the
  seal. At `ledger.max_bodies_bytes` (256 MiB), on a write or sync error, or with the writer's queue full for 30 s,
  recording stops for the rest of the run (logged once) and a last line says why, when the file still takes it:
  `{"call": null, "stopped": "cap" | "write-error" | "queue-full", "t": <ms>}`. A reopened gateway that finds it stays
  stopped. The manifest carries the reason as `bodiesStopped` (absent otherwise), and the gateway's status as
  `bodies.stopped`.
- The run's seal digests it like every record, and the manifest lists it. Unlike `spend.jsonl` it is not reconciled
  against the journal. It may be read while the run is live.
- **Native (N4).** The private record is `<run>/gateway/bodies.jsonl`, the gateway's own. For a run whose spec sets
  `record_bodies = true` and `[archive] enabled = true`, registration pre-creates `public/bodies.jsonl` (0644, owned by
  the gateway, writable only by its unit) and the plan says `gateway.recordBodies: true`; otherwise neither, and
  `public/` and the plan are as before. Registration decides from the spec alone: `openswarm run --no-archive` turns
  off the run's bundle, not the copy registration already created, so such a run still publishes its bodies, says
  `recordBodies: true` and gets `live/calls/`. The bodies writer thread appends each line it wrote to the private file to the
  copy next (flushed, never synced, as `public/calls.jsonl` is), the stop line included, so the copy is byte for byte
  the private file and complete before the ledger's seal. A copy write that fails stops the copy only (logged once);
  a reopened gateway cuts a longer copy back to the private file's repaired length and completes a shorter one that is a
  byte prefix of it from the private file. A copy that cannot follow (a failed copy write, or a copy that is not a
  prefix) is cut back to its last newline and ends with the stop line `{"call": null, "stopped": "public-copy", "t":
  <ms>}`, best effort, so the collector writes `calls/stopped.json` and a shortened copy never reads as complete. Nothing reads or writes either file before the seal beyond these appends. `public/seal.json`'s `files`
  digests the copy as `public/bodies.jsonl`.

`GET /v1/runs/{rid}/calls/{call}` (§3) serves one line, from the collector's projection: the collector creates
`<run>/live/calls/` when the plan's `gateway.recordBodies` is `true` (for a live-off run too, but reads nothing until
the seal), tails `bodies.jsonl` as it grows, and writes each complete line that parses with a numeric `call` to
`live/calls/<call>.json` unchanged (the first line per call; tmp and rename, 0600), the stop line to
`stopped.json`. A torn last line waits for its newline; a corrupt or over-16-MiB line is never written. At most
5,000,000 call files per run; past that the collector writes `stopped.json` with `"stopped": "collector-cap"`. A run
that seals without a `bodies.jsonl` has its empty `live/calls/` removed. The tail's position is kept in
`live/calls/.state.json`, so a restart continues where it stopped. The provider never opens `bodies.jsonl` for this
route. On native the collector tails `public/bodies.jsonl` the same way and writes the same files (0640 under
`--group-readable`), so `live/calls/` and the bundle's `calls/` members are byte for byte what a development run with
the same `bodies.jsonl` gets.

### 9.3 Docker prototype data and local logs

Docker uses the same v1 run, plan, snapshot, event, watch, stream, bundle and call-body routes. Its plan's
`sandbox` carries `profile: "prototype"`, `prototypeOnly: true`, `securityAcceptance: false`,
`resourceScope: "container"` and `episodeCleanup: "uid-cohort"`. These labels survive plan scrubbing and remain
visible through the API. A synthesized plan copies the labels only when a sealed manifest actually states them;
the collector never infers security acceptance from a sandbox kind. Docker episode results report process-cohort
cleanup and output byte counts. Container CPU/memory limits do not establish per-episode cgroup isolation or
per-episode CPU/memory measurements.

The v1 API is not a full raw-log export. `agent.log` is scrubbed and capped at 256 bytes per event. The bundle
contains the sanitized event stream and views, the manifest's record digest table, and optionally exact model
bodies; it does not contain the raw manifest, facts, timings, access or service logs, or full agent/runner output.
Preserve the finished run directory for those files and verify its manifest hashes before exporting it through
an operator-controlled channel. Do not expose the directory as a public HTTP file tree: raw configuration can
contain host paths and service endpoints. Model bodies may contain task data even though keys and headers are
excluded.

`src/rust/scripts/check-docker-data.py --run RUN --url PROVIDER_URL` checks a finished Docker run against the
provider: committed events and snapshots, watch/SSE resume, exact model bodies, bundle hashes/range behavior,
replay and teardown evidence, and available timing/collector measurements. It reports raw records that remain
local separately. It requires recorded, untruncated bodies and at least one admitted model call; the mock gateway
can provide that check without a paid call. This proves finished-record/API parity, not live delivery latency,
kernel isolation or security acceptance. An independent viewer oracle can be supplied with `--oracle PATH`.

For a source checkout, `python3.11 src/rust/scripts/prototype.py --bin /absolute/path/to/openswarm` starts the
default scripted prototype, collector and provider together. It prints the allocated loopback API URL and
owned run directory, keeps the API serving until Ctrl-C, and retains the session's logs and records. Use
`src/rust/examples/prototype-models.toml --check-data` for the mock-call parity check; `--check-data` is opt-in
because the default scripted spec does not call a model. `--exit-after-run` stops the API after sealing. The
launcher requires Python 3.11+, a built host binary and a configured guest image (local or pullable); it does not
install Docker or language dependencies. Its private session directory and child processes are unique to that invocation.
Readiness has a 900-second deadline, allowing for an initial image pull; after the plan, the run has the world's
duration plus 1,200 seconds. Collector sealing gets 120 seconds. Interruption first asks the orchestrator to stop
and allows 600 seconds for its bounded container cleanup before forced termination. The corresponding
`--startup-timeout`, `--run-timeout`, `--seal-timeout` and `--shutdown-timeout` flags override these limits. A forced
run termination is recorded in `launcher.json` and explicitly leaves container teardown unverified.

### 9.4 World state

A run that records world state (`world.state`, [spec reference](../reference/spec.md#worldstate)) has the world
server's `world/state.jsonl`, the world's own snapshots and diffs keyed by move ([the run
record](../reference/run-record.md#the-world-state-record) owns the file and its line shape). The collector reads it
twice, as it reads `bodies.jsonl` and the event sources:

- **As a stream source** (`state` in the source order, §4, timed by its line's `t`): each line updates the state at
  the newest move (a snapshot replaces it, a diff is applied to it), and `world.state` carries it at most once a
  second and only on change, its `state` scrubbed like any copied value and left out past 16 KiB (`stateBytes` says
  how large), so the stream stays small whatever the world. The snapshot's `world.worldState` is the last one.
- **As a projection** into `live/state/` (0700, files 0600, or group-readable on native): `state.jsonl`, every line in
  shape, byte for byte unless the stream's scrub would change its `state` (then the scrubbed state with `"scrubbed":
  true`, the record's digest kept, so it no longer matches); `snapshots.jsonl`, one `{n, offset}` per snapshot that
  holds a state, `offset` where its line starts in `state.jsonl`, written after that line; `.state.json`, the tail's
  position, so a restart cuts anything written after its last save and continues. A line out of shape, or over
  1 MiB, is skipped and counted. The directory exists only once the record does.

`GET /v1/runs/{rid}/state?at={n}` (§3) reads the index, then `state.jsonl` forward from the last snapshot at or before
`n`, applying each diff up to `n` (at most 64 MiB read). The provider never opens `world/state.jsonl`. The record is
written by a thread beside the sequencer, the projection by the collector, so with world state on nothing new runs on
the sequencer's per-event path but one queue push per move and one `state` call per `state_every` moves; with it off
(the default without `[archive]`), nothing at all.

## 10. Rollout

1. The P changes on dev and G1, then N1 to N5 on native, each with an independent review.
2. `openswarm-collector` and `openswarm-provider`, Rust crates in this repo, as two units from one binary on native
   and two child processes of `openswarm run` on dev. Host services are Rust; no Python lands here.
3. The viewer's Python tap (`src/viewer` in openswarm-viewer) adopts the same shapes and serves as the
   conformance oracle the Rust crates are checked against, with its golden counts checked in here as fixtures.

## 11. Open questions

1. Should native world events stream before the verdict? Draft: yes, labelled `guest`.
2. Should native ever show action previews? Draft: no, only the verb and ok.
3. Raw producer records for a 200-agent echo run are large. Should the bundle compress them, split them, or both?
   Decided (ADR-0006, 2026-10-16): one file, zstd with a long window; the record enters screened under `record/`
   (§3.5). Measured on call bodies, `--long` shrank them 41 times.
4. Native `public/lifecycle.jsonl` keeps probe details (guest-reported text, scrubbed by the collector) and drops
   only `log` lines. Should probe details go too?
