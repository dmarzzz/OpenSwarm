# OpenSwarm performance data: `openswarm.perf/2`

Status: fifth draft for the performance work's review, 2026-10-17, after its H0 reviews of `2c0534f`, `c92f732`,
`0cc0c6d`, `89fc7a7` and `1e22374` (OpenSwarm #8 comments 6226686970, 6227335886, 6227129831, the review of
2026-10-17 01:07Z, 6228038458 and 6228097183), with the Echo model profile addendum it proposed in 6228405700 (§9.2). This page is the contract alone (#8 A14); no binary writes any file below today.
The collector and provider code is #8 A15 and waits for sign-off; ADR-0005's probes write the diagnostic format in
§3 against this page. Conformance fixtures and their checker are [`perf-data-fixtures/`](perf-data-fixtures/README.md).

## 1. Scope

The files a run leaves behind so that the performance work (ADR-0005, [`0005-performance-optimization.md`](../../rust/docs/adr/0005-performance-optimization.md))
can measure a swarm from VM start to verified cleanup, and the run archive (ADR-0006,
[`0006-run-archive.md`](../../rust/docs/adr/0006-run-archive.md)) can keep them. Probes inside each service write
one producer format, the diagnostic record (§3). The collector, the one reader of the record
([LIVE_API §2](LIVE_API.md#2-rules)), turns it and the approved projections into five projections under `live/perf/`
(§4 to §8), copies two gateway and supervisor files through unchanged (§9, §10), and the archive bundle carries all
of them. The live routes that serve them are A15's and are listed in [LIVE_API §3](LIVE_API.md#3-routes) when they
land.

Not in scope: which metrics a probe measures, the operation and attribute lists, the sampling rates and caps the
performance work freezes, the workload, the trial supervisor and the evaluator. Those are the performance work's,
through its roadmap (`src/rust/docs/roadmap/0005-performance-optimization/`) and its source inventory
([`inventory.md`](../../e2e/performance/contract/inventory.md)) and consumer requirements
([`requirements.md`](../../e2e/performance/contract/requirements.md)). This page fixes where their output sits, how
it is keyed, how it is bounded and how it is versioned.

## 2. Files

| object | written by | record (dev) | record (native) | `live/` | bundle member | schema | key |
|---|---|---|---|---|---|---|---|
| diagnostic records | each service's diagnostic writer | `<run>/diag/<service>.jsonl` | `<run>/public/diag/<service>.jsonl` | none; collector input only | `record/diag/<service>.jsonl` | `openswarm.diag/1` | `(rid, service, incarnation, seq)` |
| samples v2 | collector | derived | derived | `live/perf/samples.jsonl`, `live/perf/summary.json` | `perf/samples.jsonl`, `perf/summary.json` | `openswarm.perf-samples/2`, `openswarm.perf-summary/2` | `(rid, ev, row)` |
| scored observations | collector | derived | derived | `live/perf/observations.jsonl` | `perf/observations.jsonl` | `openswarm.perf-observations/1` | `obs`: `(rid, scope, …)` per §5.1; `counts`: `(rid, scope, op, t, window_ms)` |
| component inventory | collector | derived | derived | `live/perf/entities.json` | `perf/entities.json` | `openswarm.perf-entities/1` | `(rid, entity, incarnation)` |
| trace spans | collector | derived | derived | `live/perf/spans.jsonl` | `perf/spans.jsonl` | `openswarm.perf-spans/1` | `(rid, trace_id, span_id)` |
| coverage | collector | derived | derived | `live/perf/coverage.json` | `perf/coverage.json` | `openswarm.perf-coverage/1` | `rid` |
| benchmark decisions | gateway | `<run>/benchmark/decisions.jsonl` | `<run>/public/benchmark/decisions.jsonl` | `live/benchmark/decisions.jsonl`, a byte copy | `benchmark/decisions.jsonl` | `openswarm.benchmark-decisions/1` | `(rid, agent, episode, index, retry, attempt)` |
| trial manifest | the trial supervisor, before the run | `<run>/benchmark.json` | `<run>/public/benchmark.json` | `live/benchmark.json`, a byte copy | `benchmark.json` | `openswarm.benchmark/1` | `rid` (through provenance) |

The member names are #8 A2's. `bundle.json` lists every member's schema string beside its size and sha256, so a
reader checks the version before parsing. `record/diag/` is a record prefix: the seal digests the diagnostic files
like every record file, and A2's screening allowlist admits the prefix because §3 forbids the values screening would
remove. Every `live/perf/` file is replaced atomically (written beside, renamed), 0600, as `samples.jsonl` is today
([LIVE_API §9.1](LIVE_API.md#91-performance-records)). The final `live/` copy and the bundle member are
byte-identical. The archiver's tables (`perf_samples`, `observations`, `entities`, `trace_spans`, `coverage`,
`decisions`) are projections of these members, one table per member, never a second parse of the record.

## 3. Rules shared by every file

| rule | statement |
|---|---|
| producers never wait | a probe hands a record to a bounded in-memory queue and returns; one writer per file dequeues, numbers and appends (§3.1). No fsync, no lock shared with the request path, and a diagnostic failure never fails the service, the ledger, a receipt or the run: it can only make a trial ineligible |
| one reader | only the collector opens `diag/`; the provider and the viewer read `live/` only. Guests never write the record: a guest's diagnostics travel on a best-effort class the relaying host service writes into its own file with `origin: "guest"` (§3.3) |
| one JSON object per line | UTF-8, keys fixed by this page, unknown keys ignored by readers, a string value at most 64 bytes except a `sha256:<hex>` digest (71) and where a field states its own bound (`cgroup` 256, `decision` by the manifest). A line's bound is its file's: `caps.line_max` from the header for a diagnostic record (§3.2, proposed 4,096 bytes), `max_decision_bytes` plus 1,024 bytes of envelope for a decisions line (§9); a derived row inherits the bound of the line it came from |
| identity | `rid` is the ULID of #8 A1. `req` is the edge's authenticated request id in A11's canonical spelling `agent-N-K`, never with the gateway's `local/` prefix; it is null where no authenticated request exists yet (§5.1). `call` is the gateway ledger's call number, `attempt` counts upstream HTTP attempts of that call from 1, and `retry` counts logical decision retries from 0; the three stay distinct. `agent` is `agent-N`. `episode` is the agent's episode from 1. `n` is the world's input `seq` |
| incarnation | every producer, VM and process reference carries an `incarnation` (from 0, the next after a restart of the same role or VM slot). An owner reference is `{"entity", "incarnation"}`; a bare entity name never identifies a lifetime |
| `src` | the pointer to the record line a row came from: `{"file", "incarnation", "seq"}` for a diagnostic record (the segment's `incarnation` and its `seq`), `{"file", "seq"}` for another file that numbers its lines (an input's `seq`, a world event's `n`, a receipt's `sequence`), else `{"file", "line"}` with the 1-based line. `file` is relative to the run directory and never a host path. Every event carries a pointer of this kind since #8 A10, each number under its source's own name (`n`, `seq`, `sequence`); [LIVE_API §5.1](LIVE_API.md#51-envelope) owns the event's shape |
| clocks | a clock domain is `host` (every host process; one kernel) or `guest:<entity>#<incarnation>` (one per VM lifetime). Durations are differences of `CLOCK_MONOTONIC` nanoseconds on one domain. A wall-clock `t` is unix ms on the row's own domain, mapped by the collector from `mono_ns` through the latest anchor of that domain written before the record (§3.2); anchors are a history, a later anchor never re-maps an earlier record, and `t` is null when the domain has no anchor. Alignment between domains is a measured bound or nothing (`coverage.clocks`, §8), never a subtraction of a host stamp from a guest stamp, and never an estimate from the collector's `clock` probe, which checks anomalies and measures no offset |
| no secrets | no key, token, socket, endpoint, port, host path, prompt, model body or guest free text in any file here. Two bounded exceptions, both validated before writing: the decision projection of §9, and `attrs` values from the performance work's list. `bodies.jsonl` ([LIVE_API §9.2](LIVE_API.md#92-call-bodies)) is the only body record |
| bounded | every file has a byte cap and, where lines are counted, a record cap, hit visibly (§3.1), never by blocking. §5 is bounded by the trial manifest's admitted work (§10 `admitted.bounds`), not by a cap of this page |
| versioned | a schema string per file (§2) and `ev`, the extractor version, on every derived row. Adding an optional field keeps the schema; removing, renaming or retyping a field, or adding a required one, raises it; a change to how rows are derived raises `ev` (§12) |
| no deduplication | two rows that differ only in `row`, `seq` or `span_id` are two measurements and both are kept |
| collector-added fields | `rid`, `src`, `t` and `phase` on every derived row, and `ev` and `row` on a sample, are added by the collector and never written by a probe: `t` from the line's `mono_ns` and its domain's anchor, `phase` from the stream's `run.phase`, which the collector derives ([LIVE_API §5.3](LIVE_API.md#53-kinds)), for a host-domain row from its `t`; for a guest-domain row only through a measured alignment (`exchange`, §3.2) or trusted bounds that truly enclose the whole measured interval and lie in one phase, else `"unknown"`. Host events inside the interval prove nothing about its ends, however many there are: the edge's head read and last byte written for a `req` lie inside the guest caller's interval (§5.1), so they can both fall in one phase while the guest interval crosses into another. The host receipt time `recv_t` is kept beside the row and never establishes its phase: a record delayed in the diagnostic queue arrives whenever it arrives, and comparing a guest duration with a receipt time bounds no transport delay. A guest-local `t` is never compared with host phase times. A `sample`, `span`, `obs` or `entity` line a probe writes carries none of them |

### 3.1 Publication, drops and caps

One writer thread per diagnostic file owns `seq`: it assigns the next number as it dequeues a record and appends in
that order, so physical order and `seq` order are the same and `seq` is gapless within a segment. Probes never hold
a `seq`. A probe whose offer finds the queue full increments a per-kind atomic drop counter and returns; no record
is built. The queue is bounded by records and bytes, whichever fills first (4,096 records and 4 MiB, the performance
work's calibration start).

**Loss.** A probe whose offer is refused also folds its offer time into an atomic minimum, `earliest_refused_ns`
(concurrent refusals keep the lower value). Before each append the writer reads the counters; while they are zero it
remembers the time, `clear_mono_ns`, and resets the minimum. When it finds them non-zero it writes one `drop` line
before the record in hand, carrying the counts since the previous `drop` line, `detected_mono_ns` (the line's own
time) and the conservative loss interval on the writer's clock: `from_mono_ns` is the lower of `earliest_refused_ns`
and `clear_mono_ns`, `to_mono_ns` is `detected_mono_ns`. A record discarded at a cap or by a write error (§Caps and
close) is in the writer's hand, so its interval starts at the earliest discarded record's writer-clock stamp: the
offer time the writer recorded when it queued a local record, or `recv_mono_ns` for a relayed guest record; a guest
record's own `mono_ns` is on another domain and never enters a loss interval. A loss whose earliest offer the writer
cannot name carries `from_mono_ns: null`. The lost records were offered inside the interval,
and nothing narrower is claimed. The interval says nothing about file position: records offered before the loss can still
be draining from the queue and appear after the `drop` line, so no reader infers a missing span's timing from the
lines around a `drop`. Detection time is not event time. Drop lines coalesce: at most one per `caps.drop_coalesce_ms`
(1,000) and one at close; a `drop` line never mixes reasons, so one wake can write up to one line per reason.

**Caps and close.** The file is bounded by `caps.bytes` and `caps.records` (provisional upper bounds, proposed 256 MiB
and 4,000,000 per file, frozen after volume and overhead checks). Past either, the writer dequeues and discards every
further record, counting each under `cap-bytes` or `cap-records` with the interval rule above, and accepts only
`drop`, `clock` and `close` lines within a 64 KiB reserve; when the reserve is exhausted it stops writing and the
segment has no `close`. At a clean exit the
writer drains the queue (within the caps), writes a final `drop` line if any counter is non-zero, then `close` with
`written` (lines of this segment after the header, including `drop`, `clock` and `close` lines), `lost` (the sum of
every counter over the segment) and `queued_unwritten` (the cumulative count of records the writer dequeued and
discarded because a cap was reached, reasons `cap-bytes` and `cap-records`; included in `lost`; the queue itself is
empty at close). A record is therefore either a line, or counted in some `drop` line's `lost`, or lost
after the last line of a truncated segment (`lost_unknown` in coverage); no fourth state exists. A segment with no
`close` line is `truncated`, and a later segment's `close` never clears it. The collector copies every `drop` into
`coverage.sources[].segments[].drops` and derives nothing across one: a span whose end falls in a loss interval of
its own domain keeps `outcome: "unknown"`. The performance work records the caps a trial used in `benchmark.json`;
the collector copies the caps each header declared into `coverage.caps`.

### 3.2 Diagnostic records: `openswarm.diag/1`

One file per service per run, made of segments: a restarted service appends a new header to the same file with the
next `incarnation`, and its `seq` starts at 1 again, which is why `src` carries both. `<service>` is one of
`controller`, `lifecycle`, `edge`, `world`, `witness`, `gateway`, `collector`, `provider`, `observer` and `host` (the
per-cgroup host sampler). Every line after a header carries `k`, `seq` and `mono_ns` (the line's time on its clock
domain; the writer's own domain unless the line says otherwise).

| line `k` | fields | meaning |
|---|---|---|
| header (`"k": "diag"`) | `v: 1`, `rid`, `service`, `entity`, `incarnation`, `clock: "host"`, `anchor: {wall_ms, mono_ns}`, `caps: {bytes, records, queue_records, queue_bytes, line_max, drop_coalesce_ms}` | the segment's identity, the host anchor pair read together at open, and the caps in force |
| `sample` | §4's row fields except the collector-added ones (§3) | one measurement or one window; the line's `mono_ns` is the end of its interval |
| `span` | §7's fields except the collector-added ones (§3) | one timed operation |
| `entity` | §6's entry fields except `src` | an entity appearing, a marker reached, quotas changing or the entity stopping; the collector merges the lines of one `(entity, incarnation)` and the latest value of each field wins |
| `obs` | §5's `obs` fields except the collector-added ones (§3) | an end-to-end duration measured at this line's `scope` |
| `clock` | `clock`, `anchor: {wall_ms, mono_ns}`, `offset_ms`, `uncertainty_ms`, `method` | an anchor for a clock domain: the writer's own (a re-anchor, at most once per 60 s) or a guest domain the writer relays (§3.3), written before the first relayed line of that domain. Anchors accumulate as a history; each applies to the lines after it, never before. `method` is `anchor` (the writer's own pair), `exchange` (a measured bounded round trip to the guest, `offset_ms` with `uncertainty_ms` at least half the round trip; for both, `offset_ms` and `uncertainty_ms` are finite numbers, and `NaN`, `Infinity` or a literal that overflows to it is rejected) or `none` (`offset_ms` and `uncertainty_ms` null); nothing else counts as alignment |
| `drop` | `lost`, `kinds: {<k>: n}`, `reason: "queue-full" \| "cap-bytes" \| "cap-records" \| "write-error"`, `detected_mono_ns`, `from_mono_ns` (or null), `to_mono_ns` | records offered inside the loss interval and never written (§3.1); the interval is on the writer's clock and localizes nothing by file position |
| `close` | `written`, `lost`, `queued_unwritten` | the last line of a clean exit of this segment (§3.1); absent after a crash, which coverage reports per segment as `truncated`, and a later segment's `close` never clears it |

A relayed line carries `origin: "guest"`, `clock: "guest:<entity>#<incarnation>"` and `recv_mono_ns`, the relaying
writer's own monotonic time when it received the record; its `mono_ns` is on the guest domain. The header's `anchor`
is also a `line_max` line: a header over `caps.line_max` is a skipped header and the segment is `header_ok: false`. A line that does not parse, exceeds `caps.line_max` or carries a value §3 forbids is skipped and counted in
`coverage.sources[].segments[].skipped`; it never stops the collector.

### 3.3 Guest diagnostics

Guest facts are authoritative and bounded: `Facts::push` in `swarm-init/src/facts.rs` holds 4,096 events and 1 MiB
per guest, its overflow ends the run, and the lifecycle helper (`openswarm-lifecycle/src/server.rs`) retains every
root fact durably before Ready is visible. Diagnostics never enter that path. They travel as a separate best-effort
class with its own queue (the limits of §3.1), recognised by the relaying host service before fact validation and
retention and routed to its diagnostic writer; whether the class is a distinct record kind on the facts channel or a
second vsock port is the performance work's choice with #8 A9's owner, and both must satisfy: no diagnostic consumes
fact capacity, none is retained as a receipt, and an overflow of the class drops diagnostics and never ends the run.
The relaying service writes a `clock` line for each guest clock domain it relays, with the guest's own anchor pair
(taken by the guest at boot and resent after a warm restore, when the domain's incarnation changes). The line's
`method` is `none` unless the performance work's probe measured a bounded exchange with that guest, in which case it
is `exchange` with the measured offset and an uncertainty of at least half the round trip; the collector's `clock`
probe ([LIVE_API §4.2](LIVE_API.md#42-one-clock-per-host)) is an anomaly check with 1,000 ms of slack and never a
source of alignment. A domain whose anchors all say `none` keeps its rows' `t` on its own clock, `coverage.clocks`
says `none`, and every row keeps `recv_t`, the host receipt time, as the one host-side bound. A guest's `mono_ns` is
never mapped through a host anchor.

## 4. Samples v2: `openswarm.perf-samples/2`

One row per measurement or per window, in `live/perf/samples.jsonl`, keyed `(rid, ev, row)`; `row` is the 0-based
line position, and a rebuild under a new `ev` is a new set of rows. Rows do not repeat the run's base fields
(`run`, `world`, `agents`, `experiment`, matrix tags); `summary.json` carries them once as `base`.

| field | type | required | meaning |
|---|---|---|---|
| `rid`, `ev`, `row` | string, integer, integer | yes | the key; `ev` is `EXTRACTOR` in the collector's `perf.rs`, 4 or higher for v2 rows |
| `entity`, `incarnation` | string, integer | yes | the component measured, an entry of `entities.json` (§6) |
| `component`, `metric`, `unit` | strings | yes | the catalogue entry (`/v1/perf/metrics`, `METRICS` in `perf.rs`); the performance work owns the catalogue |
| `value` | number or null | yes | the measurement; null only with `missing` |
| `t` | integer or null | yes | unix ms on `clock` at the end of the interval (collector-added, §3); null when the domain has no anchor |
| `clock` | string | yes | the clock domain (§3) |
| `interval_ms` | integer | yes | the window the value describes; 0 for a point measurement |
| `count` | integer | yes | measurements aggregated into `value`; 1 for a raw measurement, the window's population for a percentile or a rate |
| `phase` | string | yes | the run phase at `t`, the values of `run.phase` (collector-added, §3) |
| `outcome` | string | no | `ok`, `failed`, `cancelled`, `timeout`, `refused` or `unknown`, when the measured thing has one |
| `missing` | string | no | `not-recorded`, `dropped`, `sampled-out`, `cap` or `reset` (a counter reset or an exited entity, never a zero); present exactly when `value` is null, so an absent measurement is a row, not a gap |
| `agent`, `req`, `call`, `attempt`, `n`, `path`, `status`, `source` | | no | the dimensions a metric has: v1's `agent`, `path`, `status`, `source` (`host`/`guest`), plus `req` (A11), `call`, `attempt` and `n` |
| `src` | object | yes | §3 |

Samples come from two places: the record files v1 reads today (`READS` in `perf.rs`) and `sample` lines of the
diagnostic records. The cap stays `MAX_RUN_SAMPLES`, 5,000,000 rows per run; a run over it writes no rows and
`summary.json` says `overflow: true`, as today. The cap applies to `samples.jsonl` alone: §5 to §10 are written in
full for an overflow run, and `coverage.samples.overflow` records it.

`summary.json` (`openswarm.perf-summary/2`) is summarize.py's document over the rows `by: "run"`, plus `base`,
`sealed`, `samples`, `skippedLines`, `overflow`, `ev` and `samples_schema`. Percentiles stay nearest-rank.

**From v1.** A v1 row (`openswarm.perf-summary/1` runs, `ev` 3 or lower, the fields `SAMPLE_FIELDS`) maps to v2 with
`entity` from its component and agent (`vm` and `agent` rows to `vm:agent-N` and `agent:agent-N`, a service row to its
service, `run` rows to `host`), `incarnation` 0, `interval_ms` 0 except `stats.jsonl` windows (2,000) and
`live/metrics.jsonl` batches (their span), `count` 1, `phase` from the stream, `outcome` from `status`, and `clock`
`host` or `guest:vm:agent-N#0` from `source`. When A15 lands the collector writes v2 only and rebuilds every retained
run once (a new `ev`); `scripts/perf/extract.py` stops being the reference, and the conformance oracle becomes the
checked-in fixtures. `/v1/perf/samples` and `/v1/perf/summary` serve v2 rows unchanged.

## 5. Scored observations: `openswarm.perf-observations/1`

One `obs` line per terminal operation per measuring scope, plus `counts` lines. Unsampled: the collector writes
every observation it can derive, `MAX_RUN_SAMPLES` does not apply, and the file's bound is the trial's admitted work,
`admitted.bounds` in `benchmark.json` (§10), not a cap of this page. A write failure makes `coverage.observations.complete`
false and the trial ineligible; an observation that is missing is never silently absent, because
`coverage.observations` lists what was expected and what was written, per scope. Every terminal attempt is a row,
including a refusal, an unknown outcome and a response with no body; no drop may become a smaller census. A
guest-origin row carries `recv_t`, the host receipt time (unix ms on the host clock), beside its own `t`.

### 5.1 Scopes

| `scope` | measured by | start and end | key | required for |
|---|---|---|---|---|
| `guest-caller` | the agent's client in its VM (a performance-work probe in `swarm/benchmark.rs`), relayed per §3.3 | the caller begins encoding the request, to the caller has consumed and parsed the response | `(rid, agent, episode, op, index, retry)` | the baseline's `model.call` and `world.act` latency guardrails |
| `host-edge` | the edge's `obs` line in `diag/edge.jsonl` | the edge reads the request head, to the edge has written the last response byte | `(rid, req)` | every scored operation |
| `gateway-attempt` | the gateway's `obs` line in `diag/gateway.jsonl` | one upstream HTTP attempt: request encoded, to the upstream response consumed or the attempt failed; a pre-admission refusal is an attempt with `call: null`, `attempt: 0` | `(rid, req, call, attempt)` | every scored `model.call` |

The three scopes measure three different intervals of the same request and are never merged or substituted for one
another: host edge timing excludes the guest's encode, connect, forwarder and vsock return and parse. Guest timing is
measurement, not correctness authority; the evaluator joins it to the host rows and to the authoritative work,
accounting and native checks. The guest learns its `req` only from the edge's response header `OpenSwarm-Request-Id` (#8 A11, main `c2e12ef`;
guest-supplied identity is ignored); a `guest-caller` row for an exchange the edge never answered carries `req: null`
and joins on its own key through §9's `claimed` fields and the world inputs. An operation the client scheduled but never sent
is an `obs` row with `outcome: "unsent"` and `req: null`.

| `k` | field | type | required | meaning |
|---|---|---|---|---|
| `obs` | `rid`, `scope` | string, string | yes | §3, §5.1 |
| | `op` | string | yes | the operation, dotted: `model.call`, `world.act`, `world.view`, `world.wait`, `world.messages`, `world.rules`, `mcp`; the list is the performance work's and is copied into `coverage.ops` |
| | `agent`, `episode`, `index`, `retry` | string, integer, integer, integer | `guest-caller`; otherwise when known | the client operation identity: the operation's index within the episode in the frozen workload, and its logical retry from 0 |
| | `req` | string or null | yes | A11's authenticated id; null for an unsent operation or a guest row written before the echo exists |
| | `call`, `attempt` | integer or null, integer | `gateway-attempt` | the ledger call and the upstream attempt; `call: null`, `attempt: 0` for a refusal before admission |
| | `n` | integer | no | the input `seq` of an accepted `world.act` |
| | `origin`, `clock` | strings | yes | `guest` with the guest domain for `guest-caller`, `host` for the other scopes |
| | `precision` | string | yes | `ns` for a row from an `obs` line, `ms` for a row derived from a v1 record (`access.jsonl` carries `at_ms` and `ms` only). A fresh scored run needs `ns` rows in every scored scope; `ms` rows are diagnostic, counted apart in coverage, and never substitute |
| | `start_ns`, `end_ns` | integers | `ns` rows | monotonic endpoints on `clock` for this scope's interval; absent on an `ms` row |
| | `dur_us` | integer | yes | `(end_ns - start_ns) / 1000`, or `ms * 1000` on an `ms` row, so the evaluator's percentile estimator reads one field |
| | `first_output_us` | integer or null | `model.call` | relative to this scope's start: `gateway-attempt`, the first upstream body byte; `guest-caller`, the moment the decision was extracted from the complete response and validated (the baseline fixture does not stream), so an invalid or failed decision has null |
| | `outcome`, `status` | string, integer | yes, no | `ok`, `failed`, `cancelled`, `timeout`, `refused`, `unsent` or `unknown`; the HTTP status when there is one |
| | `bytes_in`, `bytes_out` | integers | no | request and response sizes at the measuring point |
| | `t`, `recv_t`, `phase`, `src` | | yes | collector-added (§3); `t` is the start on `clock`; `recv_t` is the host receipt time of a guest row, null on a host row |
| `counts` | `rid`, `scope`, `op`, `clock`, `phase`, `t`, `window_ms` | | yes | the key is `(rid, scope, op, clock, t, window_ms)`: one line per scope, operation, clock domain and window (1,000 ms on that domain, `t` its start), and one final line per scope and operation with `clock: null`, `t: null`, `window_ms: null`, `final: true`, cumulative over the run. Guest windows stay on their guest domain; aggregating them onto host time is the evaluator's, and windows of a domain with alignment `none` are excluded or labelled, never shifted |
| | `scheduled`, `offered`, `sent`, `edge_admitted`, `terminal`, `response_delivered`, `unsent`, `inflight` | integer or null | yes | event counts at each stage's own boundary inside the window: an operation offered in one window and terminal in the next counts once in each. Null where this scope cannot see the stage: `guest-caller` fills `scheduled`, `offered` (encoding began), `sent` (last request byte written), `terminal`, `response_delivered` (parsed by the caller) and `unsent` (scheduled and never offered); `host-edge` fills `offered` (head read), `edge_admitted`, `terminal` and `response_delivered` (last byte written); `gateway-attempt` fills `offered` (attempt started) and `terminal`. `inflight` is offered and not yet terminal at the final line (null on window lines), non-zero only on a partial run |
| | `ok`, `failed`, `cancelled`, `timeout`, `refused`, `unknown` | integers | yes | the partition of this window's `terminal`; a connect failure or a partially written request is offered and terminal (`failed` or `timeout`) with `sent` not counted, and is never `unsent`; a cancelled or timed-out operation is never counted as delivered |

Reconciliation holds on the final line of each scope and operation, cumulative over the run: `scheduled = offered +
unsent`, `offered = terminal + inflight`, `sent <= offered`, `terminal = ok + failed + cancelled + timeout + refused +
unknown`, `response_delivered <= terminal`. A window line satisfies only the last partition; stages cross windows.
Across scopes the evaluator compares bounds, never equalities: `host-edge.offered <= guest-caller.offered`, since a
guest's last byte written and the edge's head read are different events that a failure separates, and
`host-edge.edge_admitted` for `model.call` against the gateway's calls. A `counts` line is a derived total and never
replaces a missing `obs` row.

## 6. Component inventory: `openswarm.perf-entities/1`

One document, `{"schema", "rid", "ev", "entities": [...]}`, one entry per `(entity, incarnation)`. The collector
builds it from `entity` lines, `plan.json`, the lifecycle projection (N1), `services.jsonl` and the trial manifest's
`admitted.inventory` (§10, the rendered-kit census of the performance work), and reconciles them in `coverage.entities`:
every expected entity with no entry, and every entry no expectation names. The lifecycle projection establishes VM
states; a host process's state comes from its own `entity` lines and `services.jsonl`, never from the projection.

| field | type | required | meaning |
|---|---|---|---|
| `entity` | string | yes | `<role>[:<name>]`: `host`, `controller`, `lifecycle`, `edge`, `world`, `witness`, `gateway`, `collector`, `provider`, `observer`, `vm:agent-N`, `vm:env-live`, `vm:env-replay`, `vm:template`, `relay:agent-N`, `relay:env-live`, `relay:env-replay`, `forwarder:agent-N`, `init:agent-N`, `runner:agent-N`, `episode:agent-N:E`, `program:env-live`, `program:env-replay` |
| `incarnation` | integer | yes | from 0; a restart of the same role or VM slot is the next incarnation, never a new entity |
| `role` | string | yes | the part before the first colon |
| `owner` | `{entity, incarnation}` or null | yes | the logical owner: a relay's and a VM's `lifecycle`, a forwarder's and an episode's VM, a service's `host`. Ownership is not accounting ancestry |
| `accounting` | object | yes | where the resources are counted: `scope` (`cgroup`, `process`, `thread` or `task`), `cgroup` (the cgroup v2 path relative to the cgroup root, at most 256 bytes, such as `firecracker/<jail-id>` for a VM leaf outside the helper's slice; null for a thread or task), `shared_with` (`{entity, incarnation}` whose process memory this entity shares, for a relay task in the helper process or a forwarder thread in `swarm-init`; such an entity reports no RSS of its own). Never sum a parent and a child, and never sum a guest total with its host VMM total |
| `vm` | string or null | yes | the VM handle the lifecycle projection uses (the jail id, the Apple container id); null for a process |
| `agent`, `episode` | string or null, integer or null | yes | `agent-N` for an agent's VM and its components; the episode an `episode:` entry is |
| `process` | `{pid, start_id, name}` or null | yes | the process, with its start identity (`start_id`: boot id and start ticks, so a reused pid never joins) and the executable's base name, never its path; `tid` added for a thread |
| `quotas` | object | yes | `cpu_max` (the cgroup string, `"max"` or `"quota period"`), `cpuset`, `memory_max_bytes`, `memory_high_bytes`, `pids_max`; null for a value the cgroup does not set |
| `vcpus`, `guest_ram_bytes` | integers | VMs | what the guest was given |
| `host_memory_limit_bytes` | integer or null | yes | the VMM process's cgroup memory limit, which differs from `guest_ram_bytes` |
| `clock` | string | yes | the entity's clock domain |
| `markers` | object | yes | startup and lifecycle markers, each `{clock, mono_ns, src, t_host, uncertainty_ms}` or null: the instant on the clock that measured it, the pointer to its record line, and the host-aligned unix ms with its uncertainty, both null when the domain's alignment is `none`. The names are distinct and none aliases another: `requested`, `started` (process, task or listener exists), `ready_durable` (the VM's accepted Ready receipt is retained, on `vm:` entities), `exec` (the guest program or client was exec'd, on `program:` and `episode:` entities), `hello` (the world service's RPC hello complete, on `world`), `api_usable` (a service's API accepts requests), `warm_bind` (a restored guest's fresh-generation bind, on `vm:` entities), `first_work`, `completed`, `stopped`. There is no generic `ready`. A marker that does not apply is listed in `markers_na`; one that applies and is missing stays null and coverage counts it. Markers are entity fields, so span sampling cannot lose them |
| `state` | string | yes | `running`, `stopped` or `failed`; a VM's from the lifecycle projection, a process's from its own lines and `services.jsonl` |
| `src` | object | yes | §3 |

## 7. Trace spans: `openswarm.perf-spans/1`

One line per retained span in `live/perf/spans.jsonl`, keyed `(rid, trace_id, span_id)`, from `span` lines of the
diagnostic records. Spans are their own projection: the collector never folds one into `stream.jsonl` or an event,
and the provider serves them only through A15's paginated `/v1/perf/spans` route. The file is bounded (§7.1).

| field | type | required | meaning |
|---|---|---|---|
| `rid`, `trace_id`, `span_id` | string, 32 hex, 16 hex | yes | the key; lowercase hex, OpenTelemetry sizes (128-bit trace, 64-bit span), never all zero |
| `parent_id` | 16 hex or null | yes | the parent span in the same trace; null for a root |
| `links` | array | no | `{trace_id, span_id, kind}` with `kind` one of `guest-claimed` (a span id a guest reported; never a parent), `connection` (the relay connection a request travelled on), `retry-of` (the previous attempt), `follows` (a causal predecessor in another trace) |
| `req`, `call`, `attempt`, `retry`, `n`, `rpc` | | no | §3 identity, plus the world RPC id for `world.rpc.*` spans. Ids are span fields, never metric labels |
| `entity`, `incarnation` | string, integer | yes | the component that ran the operation (§6) |
| `op` | string | yes | the operation, dotted `<service>.<step>`; the list is the performance work's and is copied into `coverage.ops` |
| `clock` | string | yes | the clock domain of the endpoints |
| `start_ns`, `end_ns` | integers | yes | monotonic on `clock`; `end_ns` equals `start_ns` for an instant |
| `t`, `phase` | integer or null, string | yes | `start_ns` as unix ms on `clock`, and the run phase at `t` (collector-added, §3); the host-clock estimate for a guest span and its uncertainty are `coverage.clocks` |
| `origin` | string | yes | `host` or `guest`; a `guest` span is diagnostic and establishes no identity or acceptance |
| `outcome` | string | yes | `ok`, `failed`, `cancelled`, `timeout`, `refused` or `unknown` (the end crossed a drop) |
| `trace_sampled` | boolean | yes | whether the modulo rule selected this trace (§7.1). An error span with `false` is a partial trace: kept alone, its parents and siblings were not |
| `bytes_in`, `bytes_out` | integers | no | bytes the operation read and wrote |
| `attrs` | object | no | at most 8 keys from the performance work's attribute list (`queue_depth`, `queue_age_us`, `conn`, `reused`, `size_bucket`, `kind`), values numbers or strings of at most 64 bytes |
| `src` | object | yes | §3 |

**Ids.** The trusted host owns trace context. A request's `trace_id` is derived, not propagated: the first 16 bytes
of `sha256("openswarm.trace/1\n" + rid + "\n" + req)`, so every host service that knows the authenticated `req` joins
the trace without a header; a lifecycle trace uses `entity + "#" + incarnation` in place of `req`. `span_id` is 64
random bits minted by the service that opens the span. A guest-minted id enters only as a `guest-claimed` link and
is never a parent.

### 7.1 Bound, sampling and OpenTelemetry mapping

The file holds at most `spans.cap` spans (provisional 2,000,000) and `spans.bytes` (provisional 1 GiB) per run. The
performance work freezes the deterministic sampling rule; the collector applies it and writes the rule it used into
`coverage.spans.rule`. The rule has two parts: a trace is selected when `trace_id`'s low 32 bits modulo `rule.m` is
below `rule.k`, and every one of its spans is kept (`trace_sampled: true`); independently, every span with `outcome`
other than `ok` is kept whatever its trace (`rule.keep_errors`). An error span from an unselected trace is therefore a
partial trace, visible as `trace_sampled: false`, and a reader never treats it as complete; no tail sampling service
exists in v1. Scored observations (§5) never come from spans, so sampling spans loses no score, and the startup
markers live in §6, so sampling loses none of them either.

| this page | OpenTelemetry |
|---|---|
| `trace_id`, `span_id`, `parent_id` | `trace_id`, `span_id`, `parent_span_id` |
| `links[]` | `links[]`, with `kind` as the link attribute `openswarm.link` |
| `op` | span `name` |
| `entity`, `incarnation` | resource `service.name`, `service.instance.id` |
| `start_ns`, `end_ns` on `clock`, aligned through `coverage.clocks` | `start_time_unix_nano`, `end_time_unix_nano`; the uncertainty travels as `openswarm.clock_uncertainty_ms` |
| `outcome` | `status.code`: `ok` is `OK`, `unknown` is `UNSET`, the rest `ERROR` with `status.message` the outcome |
| `trace_sampled`, `req`, `call`, `attempt`, `retry`, `n`, `rpc`, `bytes_*`, `attrs`, `origin` | attributes under `openswarm.` |

No exporter or backend is part of this contract; the mapping exists so that one can read the file later.

## 8. Coverage: `openswarm.perf-coverage/1`

One document per run, written with every rebuild and final at seal, so missing, sampled-out and dropped data are
three different things a reader can tell apart.

| field | type | meaning |
|---|---|---|
| `schema`, `rid`, `ev`, `sealed`, `partial`, `first_failure` | | the run and the extractor; `partial` and `first_failure` are #8 A13's for a run that did not seal cleanly |
| `schemas` | object | the schema string of every file this run has, by bundle member name |
| `caps`, `ops`, `attributes` | | the caps each diagnostic header declared, by service and incarnation (§3.1), and the operation and attribute lists the performance work pinned |
| `sources[]` | array | one entry per expected source, named by its record path: `expected`, `present`, `segments: [{incarnation, header_ok, lines, skipped, bytes, first_seq, last_seq, truncated, lost_unknown, queued_unwritten, drops: [{seq, lost, kinds, reason, from_mono_ns, to_mono_ns, localized}]}]`. A segment's `truncated` is never cleared by a later segment; `localized` is false for a drop with `from_mono_ns: null`. The expected list is the native coverage matrix of #8 A9 plus every `diag/<service>` of §3.2 |
| `samples` | object | `eligible` (rows the sources support), `retained`, `overflow`, `rule` (`"all"`) |
| `spans` | object | `eligible`, `retained`, `rule: {kind: "all" \| "modulo", m, k, keep_errors}`, `partial_traces` (traces present only through kept error spans), `cap_hit` |
| `observations` | object | per `scope` and `op`: `expected` (from the authoritative records and `admitted.bounds`), `written`, `ns_rows`, `ms_rows`, `missing` (the first 1,000 keys and the total), `over_bound` (written above the admitted ceiling), and `complete` for the file |
| `entities` | object | `expected` (from `admitted.inventory`, the plan and the lifecycle projection), `present`, `unmatched` (expected with no entry, and entries with no expectation), `markers_missing` (per entity, the applicable markers left null) |
| `decisions` | object or null | `scored` (operations `admitted.scored` selects, and their bound), `written`, `complete`, `stopped`, `capture_failures`; null for a run without a trial manifest |
| `clocks[]` | array | per clock domain: `id` and `mappings[]`, the history in order, each `{file, incarnation, from_seq, to_seq, wall_ms, mono_ns, offset_to_host_ms, uncertainty_ms, method, src}`: the source segment the range belongs to (`file` and `incarnation`, since `seq` is local to one segment), the `seq` range of that segment's lines it applied to (`from_seq <= to_seq`; `to_seq` null for the current one), the anchor pair, the alignment in force for that range (`method` `anchor` for the host or `exchange` for a measured bounded round trip, both with a finite numeric offset and a finite uncertainty of 0 or more; `none` with offset and uncertainty present and null) and the `clock` line it came from. Ranges of one segment are ordered and never overlap. A row maps through the mapping of its own segment whose range holds its `seq`, so a later re-alignment or a restart never moves an earlier observation; a domain with no mapping has an empty list and its rows keep `recv_t` as their only host-side bound |
| `trial` | object or null | `campaign`, `trial`, `role` and `sha256` of `benchmark.json`; null without one |

## 9. Benchmark decisions: `openswarm.benchmark-decisions/1`

A gateway-owned approved projection, written only when the run has a trial manifest with a `decision` block. It is
the bounded exception to §3's no-body rule: the validated decision alone, never the prompt or the raw body. One line
per upstream attempt of a scored call and per pre-admission refusal of a scored operation, written when the attempt
reaches its terminal state (a complete upstream response, an upstream error or timeout, or a refusal), whether or not
a response reaches the client; the gateway cannot attest that an agent consumed a reply and this file does not claim
it. The line is written outside the ledger batch, the way N4's `calls.jsonl` is written
([LIVE_API §6](LIVE_API.md#6-producer-changes)): it is not on the agent's latency path and never fails the ledger,
admission or settlement. The collector copies it byte for byte to `live/benchmark/`.

| field | type | required | meaning |
|---|---|---|---|
| `rid`, `agent`, `episode`, `index`, `retry` | string, string, integer, integer, integer | yes | the logical decision: the operation's index within the episode and its logical retry from 0, so 3,000 decisions are reconstructed from up to 3,600 calls |
| `claimed` | object | yes | `{episode, index, retry}` exactly as the client sent them in the request's metadata. The row's `episode`, `index` and `retry` are these claims; `agent` is the edge's. The evaluator reconciles claims against native episode facts and world inputs; a claim is never identity authority |
| `req` | string | yes | A11's authenticated id |
| `call`, `attempt` | integer or null, integer | yes | the ledger call and the upstream attempt; `call: null`, `attempt: 0` for a refusal before admission |
| `t` | integer | yes | the measured terminal time of the attempt, unix ms on the host clock, taken by the gateway when the attempt reached its terminal state; not `spend.jsonl`'s `at_ms`, which is the admission time |
| `capture` | string | yes | what the gateway received upstream: `complete` (the whole body), `interrupted` (the transport ended before the body was complete; `hash` and `bytes` cover the received prefix and the row is never presented as a complete body or as no body), `none` (no body: a refusal or a failure before any byte). Invalid configuration refuses activation and is never a row |
| `downstream` | string | yes | what the gateway did with the response: `written` (the response was written to the agent's connection), `failed` (the write failed or the agent had gone), `none` (nothing to write: a refusal or an upstream failure with no body). Never a claim that the agent consumed it |
| `decoder` | string | yes | `openswarm.responses-decoder/1` (§9.1) |
| `requested_model`, `served_model` | string, string or null | yes | the model the request asked for, and the model the upstream response named; `served_model` is null when no upstream response established it (a refusal, a timeout, no body) |
| `decision` | object or null | yes | the decoded decision; null when the attempt returned no body or decoding failed. `decision_sha256` is over the module's canonical bytes |
| `valid`, `why` | boolean, string | yes, no | the decoder's verdict and, when invalid, the reason, one of the decoder's results (§9.1): `no-body`, `refused`, `transport` (exactly when `capture` is `interrupted`), `incomplete`, `outputs`, `model`, `json`, `size`, `depth`, `schema`, `duplicate`. `valid: true` implies `decision` is non-null, `served_model` equals the served pin, and `claimed` equals the row's `episode`, `index` and `retry` |
| `hash`, `bytes` | string, integer | yes | `sha256:<hex>` over the raw upstream response body bytes as the gateway received them, before parsing, and their count: the whole body when `capture` is `complete`, the received prefix when `interrupted`, the empty body when `none`. These are not the bytes `bodies.jsonl` stores (`openswarm-gateway/src/bodies.rs` redacts, reserializes and may truncate), so the two hashes are never compared |
| `decision_sha256` | string | no | `sha256:<hex>` of the canonical JSON (sorted keys, no whitespace) of `decision`; separate from `hash` |
| `src` | object | yes | `{"file", "line"}`: the exact `calls.jsonl` (native `public/calls.jsonl`) line of the attempt, or the `access.jsonl` line of a pre-admission refusal |
| `request_recipe`, `response_profile` | objects | when `admitted.decision` pins a profile | the Echo request and response checks of §9.2, together on every row of a pinned trial and on none of an unpinned one |

### 9.1 The decoder: `openswarm.responses-decoder/1`

The decoder is the performance work's, reviewed and landed on main `dc98212`: the Python reference
`src/e2e/performance/contract/responses_decoder.py` and the production Rust `openswarm_proto::benchmark_decision`,
both replaying the raw-byte corpus `src/e2e/performance/contract/responses-corpus.jsonl` (169 cases). This page
references it and keeps no implementation of its own; the fixture checker imports the Python module by path and runs
that corpus. Its rules, owned by that module: a 1 MiB bound on the raw response, nesting depth 8, a pinned decision
text limit `max_decision_bytes` of at most 4,096 bytes with depth 3, separate `requested_model` and `served_model`
pins, strict rejection of duplicate JSON keys, numeric bounds (128 bytes, exponent 100), and this precedence of
reasons: `configuration`, `model` (the request pin), `transport` or `no-body`, `refused` (a non-2xx status or a
refusal part), then the byte, UTF-8, depth, numeric, `json` and `duplicate` checks, then the envelope (`model` the
served pin, `incomplete`, `outputs`) and the decision (`schema`: not `{"order"}` or not a permutation of 0 to 9 as
exact integers). `configuration` refuses activation and never appears in a row; `transport` is the result of an interrupted attempt and appears with `capture: "interrupted"`. On success
`decision` is `{"order": [...]}`, `valid` is true, and `decision_sha256` is the module's `Decision.sha256()`.

The key is `(rid, agent, episode, index, retry, attempt)`. Completeness is the file's purpose: every scored call has
a line per attempt and every scored refusal has one, or the trial is ineligible. The file has its own caps, declared
in a first-line header `{"k": "decisions", "v": 1, "rid", "caps": {bytes, records, queue_records, queue_bytes}}`
(proposed 256 MiB, 1,000,000, 4,096 and 4 MiB); a write or queue failure appends `{"k": "stopped", "why", "t"}` when
the file still takes it, the gateway's status says `decisions.stopped`, and `coverage.decisions.complete` is false
with the failure in `capture_failures`. The gateway refuses to activate decision capture for a manifest whose
`decision`, `scored` or `bounds` block is missing or invalid; the archive still copies such a manifest through
unread. A digest alone, a guest's claim or an optional body recording never stands in for this file.

### 9.2 The Echo model profile: `openswarm.echo-model-profile/1`

An additive pair of objects on every §9 row when the trial manifest pins the Echo recipe and profile
(`admitted.decision.profile`, §10). Neither object holds request text, response text or a provider string outside
the enums below; a value that is unknown, oversized, of the wrong type or disallowed is published as `invalid`
without echoing it. Both are computed by the gateway at the attempt's terminal state from complete raw bytes, before
any optional body recording discards, redacts or truncates them, and neither claims that the agent consumed the reply.

```json
{"request_recipe": {"descriptor_sha256": "sha256:<64 hex>", "verdict": "match", "why": null},
 "response_profile": {"id": "openswarm.echo-model-profile/1", "verdict": "match", "why": null,
                      "served_tier": {"state": "value", "value": "default"},
                      "reasoning_tokens": {"state": "value", "value": 0},
                      "effort_echo": {"state": "missing", "value": null}}}
```

| field | meaning |
|---|---|
| `request_recipe.descriptor_sha256` | the admitted `admitted.decision.descriptor_sha256`, the same on every row; never a guest-supplied hash |
| `request_recipe.verdict`, `why` | the complete parsed post-policy outbound request, before dispatch and before any body redaction, against the fixed recipe the descriptor generates for the edge's `agent` and the canonical claimed `episode`, `index` and `retry`. `match` with `why: null`; `mismatch` with `request-mismatch` (an extra, missing or altered field, prompt, setting or metadata) or `claims-invalid` (claims the recipe cannot be generated for); `unavailable` with `no-post-policy-request`, which a pre-admission refusal (`call: null`) always is. The claims stay claims (§9 `claimed`), and the upstream `attempt` stays apart from the logical `retry` |
| `response_profile.id` | `openswarm.echo-model-profile/1` |
| `served_tier`, `reasoning_tokens`, `effort_echo` | each `{state, value}`, `state` one of `value`, `missing`, `invalid`, `unavailable`; only `value` carries a non-null value, and `missing` never means zero. `served_tier` is one of `default`, `auto`, `priority`, `flex`, `scale`; `effort_echo` is one of `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `missing` when no effort property was supplied (an absent or null `reasoning` container or an empty one) and `invalid` for a supplied null effort; `reasoning_tokens` is an exact JSON integer from 0 to 2^53 - 1, never a boolean, a float or `-0` |
| `response_profile.verdict`, `why` | independent of the decoder's `valid` and `why`. `unavailable` exactly when the shared response stage of §9.1 fails (no body, an interrupted transport, an HTTP refusal, the model pin, an invalid or ambiguous outer envelope): every field is `unavailable`, `why` is the row's own `why`, and nothing is salvaged from ambiguous JSON. Once that stage passes the profile is computed even when a later output item is a refusal or the decision is invalid. `match` with `why: null` exactly when the tier is `default`, the count is the integer 0 and the effort is `missing` or `none`; otherwise `mismatch` with `why: "model-profile"`. A completed HTTP 200 content refusal is generic `refused` with either verdict |

The descriptor is sealed with the trial: `admitted.decision.descriptor` carries the canonical `swarm benchmark
--describe` object and `descriptor_sha256` is the sha256 of its canonical bytes (sorted keys, no whitespace, ASCII
escapes, at most 64 KiB), so the digest is reproducible from the bundle and a digest alone never stands in for it.
A scored attempt without its pair, or with a pair the checker rejects, makes the trial ineligible; a queue overflow,
a partial write or a parse error never becomes a match. The profile observation is the performance work's
`observe_echo_profile` in `src/e2e/performance/contract/responses_decoder.py`, which reuses the decoder's strict
envelope parser and precedence and is replayed by its 32-case profile corpus and 104 observation cases; the recipe
is its `recipe.py` and `fixtures/echo-describe.json`. This page fixes the row shape; the fixture checker holds rows
and manifests to it, and the performance work's tests hold the producer to the corpora.

## 10. The trial manifest: `openswarm.benchmark/1`

The supervisor writes `benchmark.json` beside the spec before the run. OpenSwarm copies it byte-identical into the
record before the first VM starts (`<run>/benchmark.json`; native `public/benchmark.json`, like N2's plan), the seal
digests it, the collector copies it to `live/benchmark.json`, the bundle carries it as `benchmark.json`, and
`provenance.json` (#8 A5) carries `benchmark: {sha256, campaign, trial, role}`. OpenSwarm never edits it, so it carries no
`rid`; the campaign's own manifest maps trial ids to rids. A run without one is not a trial: no §9 file, and
`coverage.trial` is null.

The file is an envelope around the performance work's own execution document, `openswarm.performance-execution/1`
(`src/e2e/performance/contract/execution.py`, main `e2c0525`), which the archive copies opaquely and never
interprets. The performance work's strict adapter validates that document and writes the `admitted` block the
gateway and the collector read; an envelope without `admitted` is a diagnostic trial, never a scored one.

| field | type | required | meaning |
|---|---|---|---|
| `schema` | `"openswarm.benchmark/1"` | yes | |
| `campaign`, `trial` | strings | yes | the campaign and the trial within it |
| `role` | string | yes | `baseline`, `candidate`, `calibration` or `diagnostic` |
| `execution` | object | yes | the performance-owned execution document, with its own `schema` string; opaque to OpenSwarm, at most 64 KiB |
| `admitted` | object | scored trials | the adapter's output over `execution`: `decision` (`decoder`, `requested_model`, `served_model`, `max_decision_bytes` at most 4,096; the 1 MiB raw bound is the decoder's own and is never a pin; and for an Echo trial `profile`, `descriptor` and `descriptor_sha256` together, §9.2), `scored` (the operations and selection rule, copied into `coverage.decisions.scored`), `bounds` (the finite admitted work: `workload` and `retries` per operation, `auxiliary` per source and operation, `root_probes`, and `observations` as a ceiling per scope) and `inventory` (every expected `{entity, incarnation}` with its applicable markers). The gateway refuses decision capture and the supervisor refuses admission without a valid `admitted`; the collector reads `bounds` and `inventory` for coverage and refuses nothing |
| `pins` | object | yes | the frozen inputs: workload hash, host profile, kit and image digests, probe set version, the §3.1 caps, the §7.1 spans rule, the observation budget |

OpenSwarm requires a JSON object of at most 256 KiB with `schema`, `campaign`, `trial`, `role`, `execution` and
`pins` valid, and `admitted` of the shape above when present. Everything inside `execution` passes through unread.
The performance work owns the meaning of every field; the fixture's values are illustrative and are not an admitted
production trial.

## 11. Observation budget

One budget covers everything that observes a running run: the probes, the collector, the provider and its watchers.
It is LIVE_API §9's `run slowdown` row, at most 2% with four watchers, measured by the performance work's paired
overhead harness (ADR-0005 P6) with required evidence (the Witness journal, the ledger, root receipts) on in both
arms, and it is never stacked: a probe budget, a collector budget and a watcher budget do not add up to three
allowances. The 100-agent baseline and the 200-agent observation test keep separate admitted resource profiles, and
nothing on this page claims that the proposed caps meet the budget; the harness decides. Packing and uploading the
archive bundle run after seal and have a separate post-run budget the performance work sets; the collector times
them as `collector.archive.pack` and `collector.archive.upload` spans so the number is in the data. Collection on an
idle host before the next trial is #8 A13's `archiveIdle` ([`LIVE_API.md` §3.1](LIVE_API.md#31-host)); on a native
host it is read from each run's `push.json` in the export.

## 12. Versioning

The contract version is `openswarm.perf/2`; the `/1` is today's `perf.rs` output (`samples.jsonl` v1 rows and
`openswarm.perf-summary/1`). Each file carries its own schema string (§2), and `bundle.json` lists them. The one
rule, stated once in §3: adding an optional field keeps the schema; removing, renaming or retyping a field, or adding
a required one, raises it, and the provider then serves both for one release. `ev` rises with every change to how
rows are derived, and a run rebuilt under a new `ev` is a new set of rows that the archiver stores beside the old,
keyed by `ev`. A reader that meets a schema it does not know skips the file and says so; it never guesses.

## 13. Owners

| the archive work (#8, RM-0006) | the performance work (ADR-0005, RM-0005) |
|---|---|
| this page's file layout, member names, keys, schema strings and `ev` rule | the probes in every service and what they measure |
| the diagnostic record's envelope (§3.1, §3.2: header, segments, `seq`, `drop`, `close`, caps mechanics) | the metric catalogue, the operation and attribute lists, the clock-domain assignments per probe, the guest diagnostic transport (with A9's file reservations), the `exchange` alignment probe |
| the collector's derivations, the `live/` copies, bundle membership and seal rules | the semantics of scopes, spans, entities, markers and decisions; the decoder |
| `coverage.json`'s shape and the archiver's tables | the sampling rule, the cap values, the admitted bounds and inventory, the decoder (§9.1) and the budget, frozen before comparisons |
| `provenance.json`'s `benchmark` block, the `benchmark.json` envelope and the pass-through of `execution` | the execution document, its strict adapter and the `admitted` block, the workload, the trial supervisor and the evaluator |
| §9.2's placement, row shape and checker, and A15's byte copy of both objects through `live/` and the bundle | the Echo recipe and descriptor, its strict validation, the gateway's request comparison, the profile observation and its corpora |

### Decisions carried from the H0 review (2026-10-17)

| question | decision |
|---|---|
| trace ids | derived from `rid` and the authenticated `req` (§7); no guest parent authority, guest links stay labelled |
| scored scopes | guest caller E2E is required for `model.call` and `world.act`; host edge and gateway attempt observations are also required (§5.1) |
| diagnostic queue | 4,096 records and 4 MiB, whichever fills first; file and span ceilings are provisional upper bounds frozen after volume, headroom and overhead checks |
| counts windows | 1,000 ms |
| decision hash | the raw upstream body hash and count are retained; a canonical decision digest is a separate optional field (§9) |
| relay and forwarder | distinct entities with their real shared accounting owners and no RSS of their own (§6) |
| budget | one combined 2% allowance with required evidence on; the 100-agent baseline and the 200-agent observation test keep separate profiles (§11) |

### Decisions carried from the second H0 review (2026-10-17, comment 6227335886)

| question | decision |
|---|---|
| counts | stage counters are events at their own boundaries; reconciliation only on cumulative final lines; `inflight` on partial runs; never-offered `unsent` distinct from offered-but-not-sent terminal attempts; no equality between the guest's last byte written and the edge's head read (§5) |
| markers and clocks | each marker keeps its local `{clock, mono_ns, src}`; host-aligned time and uncertainty are additional and nullable; anchors are a history; guest counts carry their clock domain; a guest row's phase is `unknown` unless §3's rule proves it; alignment is `exchange` or `none`, never the collector's anomaly probe (§3, §5, §6, §8) |
| marker names | `ready_durable` (VM), `exec` (guest program), `hello` and `api_usable` (world service RPC and API), `warm_bind` (fresh warm bind) stay distinct; no generic `ready` alias (§6) |
| loss | a conservative loss interval on the reporting clock, detection time apart from event time, no timing inferred from file position, frozen reserve, cap and `close` counter semantics (§3.1) |
| decisions | captured at terminal completion, error or refusal regardless of delivery; `served_model` nullable; `t` is the measured terminal time; the raw response hash is never compared with `bodies.jsonl` (§9) |
| decoder | one decoder, the performance work's (§9.1); this page and its checker reference it and run its corpus instead of carrying a second or third implementation |
| guest phase | an unaligned receipt never establishes a guest event's phase; without a measured alignment or a causal boundary that brackets the whole interval the phase is `unknown` and `recv_t` is kept apart (§3) |
| alignment history | every historical clock mapping carries its own offset, uncertainty, method and validity range, so re-alignment never moves an old observation (§8) |
| loss intervals | cap and write-error losses carry a conservative interval from the earliest discarded record's writer-clock stamp (offer or receive time, else null), concurrent queue-full refusals keep the lower offer time, and `queued_unwritten` is the cap-discarded cumulative count (§3.1) |
| interrupted attempts | a decisions row with `capture: "interrupted"` and `why: "transport"` keeps the received prefix's hash and count apart from completeness (§9) |
| mapping scope | a clock mapping's range belongs to one source file and incarnation, ordered and non-overlapping, with method-dependent offset and uncertainty fields validated (§8) |
| guest diagnostics | a separate best-effort transport and queue, apart from the authoritative facts stream, owned by the performance work with A9's file reservations; A15 sees only the validated relayed records (§3.3) |
| execution document | `openswarm.performance-execution/1` is performance-owned; the archive copies it opaquely inside `benchmark.json` and reads only the adapter's `admitted` block (§10) |

### Decisions carried from the third H0 review (2026-10-17, comment 6228097183, and the addendum 6228405700)

| question | decision |
|---|---|
| guest phase bounds | no bracket example; the edge's events sit inside a guest caller interval and never enclose it, so without truly enclosing trusted bounds or a measured alignment the phase is `unknown` (§3) |
| measured offsets | `anchor` and `exchange` offsets and uncertainties are finite numbers; `none` keeps explicit nulls; the checker rejects `NaN`, `Infinity` and overflowing literals (§3.2, §8) |
| Echo profile | an additive `request_recipe` and `response_profile` pair per decision row of a pinned trial, four field states, fixed enums and codes, the descriptor sealed in the manifest with its digest (§9.2) |

### Open for the next review

1. The `exchange` alignment probe (§3.3): whether the first baseline measures guest offsets at all, or runs every
   guest domain as `none` with `recv_t` as the only host-side bound.

This page is a draft until the performance work signs off on it in OpenSwarm #8; A15 starts after that.
