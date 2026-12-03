# Performance experiments

Offline dev tools for timing OpenSwarm runs: run one spec several times, pull every
latency the records hold into one NDJSON dataset, summarize it as exact percentiles and
draw it. Bash and Python 3.9 stdlib only; every Python script runs as `python3 -I`. They
read run directories and never write into them (`matrix.sh` only adds `collector.log` and
`run.log`, as `scripts/live-demo.sh` does).

| file | does |
|---|---|
| `matrix.sh <spec.toml> <n> <image> [runs-dir]` | runs the spec n times in sequence, collector attached, writes `<runs-dir>/matrix-<ts>.json` |
| `extract.py <run-dir>...` | one NDJSON row per measurement on stdout |
| `summarize.py <samples.ndjson> [--by experiment]` | n, p50, p90, p95, p99, max, mean per metric; Markdown table on stdout, JSON beside the samples |
| `figure.py <samples.ndjson> --out <png>` | small multiples, one panel per ms metric, one row per experiment |
| `report.py <samples.ndjson> --out <html>` | standalone latency dashboard with run, action and call totals |

These tools retain calls, raw token counts, latency and request outcomes. They do not
calculate or display money. Extraction ignores monetary fields in older run records;
summary and dashboard generation also omit historical `usd` samples. Missing usage
stays missing. Existing run records and published reports are never rewritten.

Offline regression checks (from the repository root):

```sh
python3 -I -B -m unittest discover -s src/rust/scripts/perf -p 'test_*.py' -v
```

The three CLI tests use temporary synthetic records to check exact token counts,
call/action totals, latency, refusal status, missing usage, read-only extraction,
and Markdown/JSON/HTML generation from historical samples containing money.

## Running an experiment

```sh
export OPENSWARM_BIN=~/.cache/osw-int-rel/release/openswarm   # a release build
export OPENSWARM_DEV_ROOT=$PWD                                 # this src/rust
scripts/perf/matrix.sh examples/nanocodex-5-live.toml 3 openswarm-guest:live ./runs
```

`matrix.sh` refuses to start while any `openswarm run` is alive, checks again before every run, and holds
`<runs-dir>/.matrix.lock`, so two apple runs never overlap. For each index it starts
`openswarm run`, waits for the new run directory's `config.json`, attaches
`openswarm collector <run> --host <name>` (`OPENSWARM_HOST`, default `hostname -s`), waits
for the run and then for the collector (`--idle-timeout 120`, so a run that dies without
sealing frees it after 2 min), and prints one line:

```
matrix: 2/3 nanocodex-5-live-20261014t072138z exit 0 wall 332.9 s collector exit 0
```

It stops on the first run that exits non-zero and says which log to read. The matrix
manifest (`openswarm.perf-matrix/1`) is rewritten after every run, with `state`
`running`, `stopped`, `interrupted` (INT or TERM; the current run is stopped and waited
for) or `done` and per run `index`, `run`, `exit`, `wallMs` (the
script's own clock, spawn to exit) and `collector`. Then:

```sh
cd runs
python3 -I $OPENSWARM_DEV_ROOT/scripts/perf/extract.py $(python3 -I -c 'import json,sys; print(" ".join(r["run"] for r in json.load(open(sys.argv[1]))["runs"] if r["run"]))' matrix-<ts>.json) > samples.ndjson
python3 -I $OPENSWARM_DEV_ROOT/scripts/perf/summarize.py samples.ndjson --by experiment   # or --by run, --by agents
python3 -I $OPENSWARM_DEV_ROOT/scripts/perf/figure.py samples.ndjson --out latency.png
```

`extract.py` tags each row with `experiment` (the spec's `name`) and, when a
`matrix-*.json` beside the run lists it, `matrix` and `index`.

## The sample row

```json
{"run":"nanocodex-6-20261014t082808z","world":"commons","agents":6,"experiment":"nanocodex-6",
 "component":"edge","metric":"request_ms","value":7,"unit":"ms",
 "agent":"agent-3","path":"/world/act","status":200,"t":1791966563210}
```

`agent` is normalized to `agent-N` (`local/agent-05` becomes `agent-5`). `t` is the epoch ms
the measurement refers to, usually its end. `source` (`host` or `guest`) is set on vm rows. `req`,
on edge and gateway rows, is the request id in its one spelling, `agent-N-K` (an older record's
`local/agent-N-K` loses its namespace), the `src.req` of the matching `edge.request` or `model.call` event.
Every record file is optional: a missing one yields no rows, a torn last line is skipped
with a note on stderr.

## Metrics and where they come from

| component | metric | unit | from | meaning |
|---|---|---|---|---|
| vm | `start_wait_ms` | ms | timings host `start.atMs − start.ms − starting.atMs` | host: `starting` until a start permit is acquired (the queue for start slots) |
| vm | `start_ms` | ms | `timings.jsonl` host `start` | host: permit acquired → sandbox started + facts connected; excludes the permit wait |
| vm | `start_run_ms` | ms | timings host `start.run` | host: permit acquired → `container run --detach` returned (apple; the VM exists, its guest booting) or the jailer spawned (firecracker); includes the provider's own start slot |
| vm | `start_verify_ms` | ms | timings host `start.verify` | host: `start.run` → `container inspect` matched (apple) or the VMM read back (firecracker) |
| vm | `start_facts_ms` | ms | timings host `start.facts` | host: `start.verify` → the facts reader handed over (it connects in the background); `start_run_ms + start_verify_ms + start_facts_ms = start_ms` exactly |
| vm | `facts_first_ms` | ms | timings host `facts.first` | host: `start` ended → the guest's first parsed fact arrived (its version header: socket connect + header, not boot); after `start`, not part of it |
| vm | `boot_ms` | ms | timings guest `boot` | guest claim: guest uptime when its init reported boot done |
| vm | `runner_start_ms` | ms | timings guest `runner-start` | guest claim: launching the runner |
| vm | `guest_ready_ms` | ms | timings guest `ready` | guest claim: runner start until ready (probes passed) |
| vm | `host_ready_ms` | ms | timings host `ready` | host: `starting` until the host saw the guest ready (includes the permit wait) |
| vm | `runner_exit_ms` | ms | timings guest `runner-exit` | guest claim: runner lifetime |
| vm | `teardown_ms` | ms | timings host `stopped` − guest `runner-exit` `atMs` | host clock: runner exit received until the sandbox is stopped with proof |
| vm | `stopped_ms` | ms | timings host `stopped` − host `starting` | the sandbox's whole life on the host clock |
| orchestrator | `image_ms` | ms | timings host `image` (agentless) | once per run, before any start permit: the provider's `prepare` (host checks, `container image inspect`, a pull if remote); not in `start_ms` |
| orchestrator | `open_ms`, `close_ms`, `replay_ms`, `seal_ms` | ms | timings phases `open`/`close`/`replay`/`seal` (agentless) | when present (a coming change); absent in the runs below |
| orchestrator | `record_bytes` | B | timings `record` line `bytes` | when present; absent below |
| orchestrator | `first_ready_to_open` | ms | open − earliest host `ready` | how long the first ready agent waited for the world to open |
| orchestrator | `last_ready_to_open` | ms | open − latest host `ready` | the orchestrator's own gap after the last agent was ready |
| edge | `request_ms` | ms | `access.jsonl` `ms`, by `path` and `status` | edge request time, per request |
| edge | `bytes`, `bytes_in` | B | access `bytes_out`, `bytes_in` | response and request size per request |
| gateway | `model_rtt_ms` | ms | `spend.jsonl` `ms` | gateway request receipt until settled: body read + admission + the provider call, per settled call; `t` is the receipt (`at_ms`) |
| gateway | `admission_ms` | ms | `calls.jsonl` `t − at_ms` | request receipt until the dispatched line is queued for the `calls.jsonl` writer |
| gateway | `refused` | calls | spend rows with `basis: refused` and an agent | one row (value 1) per refused agent call, with `status`; the agentless startup `/v1/models` 401 is skipped |
| gateway | `input_tokens`, `output_tokens`, `cached_tokens` | tokens | `spend.jsonl` | recorded counts per call; absent counts produce no samples |
| agent | `think_ms` | ms | `access.jsonl`: an act's `at_ms` − the latest `at_ms + ms` of the same agent's `/world/` requests (any status) that started strictly before the act and had ended by then | per `/world/act`: how long the agent took to decide between its last answer from the world (a view, a wait, a rules read, an earlier act) and acting, its model round trips included; `t` is the act's `at_ms`, with `agent` and `path=/world/act`; an act with no earlier finished `/world/` request has no sample |
| world | `act_p50_ms`, `act_p95_ms` | ms | `stats.jsonl` `actP50Ms`, `actP95Ms` | world act handling over the 2 s window; only windows with acts |
| world | `loop_lag_p95_ms` | ms | stats `loopLagP95Ms` | world event-loop lag, every 2 s |
| world | `requests_per_s` | 1/s | stats `requestsPerS` | world request rate, every 2 s |
| collector | `lag_p50_ms`, `lag_max_ms` | ms | `live/metrics.jsonl` `lagMs` per batch (`appendedAt`) | when present (a coming change); absent below |
| collector | `stream_bytes`, `events` | B, events | `live/cursor.json` `streamBytes`, `seq` (else the stream file) | size and length of the live stream |
| run | `wall_ms` | ms | `manifest.json` `wallMs` (else `live/row.json`) | spec to sealed record |
| run | `acts`, `calls` | acts, calls | `live/row.json`, manifest `ledger.calls`, `final.json` | run totals |

The open time is the `open` timing when present, else the `world.open` event of
`live/stream.jsonl`, else `cursor.json`'s `pipeline.merge.open_t`. A run without
`manifest.json` (still running, or failed before sealing) gives everything else.

Percentiles in `summarize.py` and the p50 tick in `figure.py` are nearest-rank over the
sorted samples: the p-th percentile of n values is the ⌈p/100·n⌉-th smallest, always a
real sample. With n ≤ 19, p95 is the max; with n ≤ 99, p99 is.

## Caveats

- **`think_ms` includes the agent's model round trips.** Only `/world/` requests bound the gap, so every model call between the world's last answer and the act is inside it (the round trip is its own metric, `gateway model_rtt_ms`; subtract it per agent for the client's own time). A `/world/` request still in flight when the act starts (a long `/world/wait`) is not a bound: the gap runs from the last one that had finished.
- **Edge `ms` on `/v1/responses` includes the model call.** The edge forwards to the
  gateway, which calls the provider, so `edge request_ms /v1/responses` ≈
  `gateway model_rtt_ms` + a few ms. Compare them for the edge and gateway overhead; do not
  add them.
- **`/world/wait` is a long poll** (it returns at the next event or after about 8 s), so
  its `request_ms` measures how long agents waited for the world, not edge speed.
- **Access `at_ms` is the request start**; the `t` of an edge row is `at_ms + ms`.
- **`model_rtt_ms` is not only the provider.** The gateway times it from request receipt
  (`server.rs`, `t0` in `handle`), so it includes reading the body and admission (the
  ledger admission and the dispatched line) as well as the upstream call. `spend.at_ms`
  equals `calls.at_ms`, the receipt time; a `model_rtt_ms` row's `t` is that time, the
  start of the measurement, not its end. Subtract `admission_ms` for an upper bound on
  the time spent upstream.
- **`start_ms` excludes the wait for a start permit.** `openswarm run` bounds starts in
  flight with a permit (`run.rs`, the `gate`), and `start` is timed from the permit, so
  the queue shows up only in `start_wait_ms` and `host_ready_ms`.
- **The guest boots inside `start_run_ms`.** `container run --detach` returns once the VM's
  init is running, so the guest's `boot_ms` (its own uptime claim) is mostly inside the
  `start.run` window, and whatever of the guest's start is left runs on through `start.verify`
  and `facts_first_ms` (the window ends when the guest's first facts line arrives). Never add
  `boot_ms` to the start sub-phases. The sub-phases sum to `start_ms` exactly (each is the
  difference of whole ms since the permit); the permit wait is `start_wait_ms` and the
  per-run `image_ms` is before both. `docker`, `process` and a firecracker restore write no
  sub-phases.
- **Guest clocks are claims.** `boot_ms`, `runner_start_ms`, `guest_ready_ms`,
  `runner_exit_ms` and the facts' `up`/`guestT` are measured inside the guest and the host
  cannot check them; the `atMs` on those timing lines is the host's receipt time. Use
  `host_ready_ms`, `start_wait_ms` and `start_ms` for anything you compare across machines.
- Edge requests answered in under 1 ms are logged as `0`; on the figure's log axis they
  sit on the floor (0.1 ms) and each panel says how many.
- `act_p50_ms`/`act_p95_ms` are 0.0 placeholders in windows without acts; those windows are
  dropped. Each stats sample is itself a window percentile, so the summary's p95 of
  `act_p95_ms` is a percentile of percentiles.
- `/v1/models` 401 at startup is the gateway's own key check (`basis: refused`, no agent);
  it is not a model call and is skipped. Refusals of agents' calls are kept as
  `gateway refused` rows; none of the five runs below has any.
- `stopped_ms` and `teardown_ms` need both ends recorded; an interrupted run gives none.

## Example: five recorded runs on 2026-10-14

`nanocodex-5-live-20261014t070443z`, `nanocodex-5-live-20261014t072138z`,
`nanocodex-15-20261014t080615z`, `nanocodex-6-20261014t082808z`,
`market-6-20261014t084002z` (apple sandbox, `gpt-6-luna`, 300 s worlds).
The historical summary below retains latency and usage measurements:

```sh
python3 -I scripts/perf/extract.py <those run dirs> > samples.ndjson
python3 -I scripts/perf/summarize.py samples.ndjson --by experiment
```

| component | metric | unit | n | p50 | p90 | p95 | p99 | max | mean | market-6 p50 / p95 (n) | nanocodex-15 p50 / p95 (n) | nanocodex-5-live p50 / p95 (n) | nanocodex-6 p50 / p95 (n) |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| collector | events | events | 5 | 2278 | 4845 | 4845 | 4845 | 4845 | 2696 | 2034 / 2034 (1) | 4845 / 4845 (1) | 1969 / 2352 (2) | 2278 / 2278 (1) |
| collector | stream_bytes | B | 5 | 639892 | 1399587 | 1399587 | 1399587 | 1399587 | 769285 | 567775 / 567775 (1) | 1399587 / 1399587 (1) | 567625 / 671544 (2) | 639892 / 639892 (1) |
| edge | bytes `/v1/responses` | B | 3040 | 52498 | 58623 | 66147 | 82803 | 105337 | 52610 | 54241 / 66056 (455) | 51572 / 64373 (1165) | 52576 / 69211 (939) | 52391 / 67720 (481) |
| edge | bytes `/world/act` | B | 521 | 211 | 212 | 212 | 218 | 238 | 209.5 | 207 / 218 (40) | 212 / 212 (173) | 210 / 212 (190) | 212 / 212 (118) |
| edge | bytes `/world/messages` | B | 59 | 1456 | 3934 | 4995 | 5604 | 5604 | 1708 | 223 / 224 (9) | 1781 / 2217 (16) | 1557 / 5122 (31) | 757 / 757 (3) |
| edge | bytes `/world/rules` | B | 116 | 1630 | 1631 | 1631 | 1631 | 1631 | 1568 | 1316 / 1316 (23) | 1631 / 1631 (45) | 1630 / 1630 (30) | 1630 / 1630 (18) |
| edge | bytes `/world/view` | B | 1161 | 1787 | 2879 | 2937 | 3039 | 3210 | 1723 | 457 / 483 (193) | 2576 / 2810 (390) | 2135 / 2966 (397) | 1270 / 1464 (181) |
| edge | bytes `/world/wait` | B | 1691 | 202 | 209 | 212 | 232 | 232 | 203.3 | 202 / 210 (241) | 202 / 212 (647) | 202 / 219 (531) | 202 / 212 (272) |
| edge | bytes_in `/v1/responses` | B | 3040 | 133502 | 246876 | 289305 | 400359 | 492761 | 145823 | 105638 / 185166 (455) | 127514 / 240979 (1165) | 183580 / 384184 (939) | 119408 / 232406 (481) |
| edge | bytes_in `/world/act` | B | 521 | 176 | 285 | 340 | 395 | 434 | 193.2 | 172 / 172 (40) | 176 / 309 (173) | 176 / 369 (190) | 176 / 177 (118) |
| edge | bytes_in `/world/messages` | B | 59 | 99 | 99 | 99 | 99 | 99 | 99 | 99 / 99 (9) | 99 / 99 (16) | 99 / 99 (31) | 99 / 99 (3) |
| edge | bytes_in `/world/rules` | B | 116 | 96 | 96 | 96 | 96 | 96 | 96 | 96 / 96 (23) | 96 / 96 (45) | 96 / 96 (30) | 96 / 96 (18) |
| edge | bytes_in `/world/view` | B | 1161 | 95 | 95 | 95 | 155 | 156 | 96.9 | 95 / 95 (193) | 95 / 95 (390) | 95 / 95 (397) | 95 / 95 (181) |
| edge | bytes_in `/world/wait` | B | 1691 | 150 | 157 | 158 | 158 | 159 | 147.9 | 157 / 158 (241) | 145 / 151 (647) | 151 / 151 (531) | 150 / 151 (272) |
| edge | request_ms `/v1/responses` | ms | 3040 | 1944 | 3077 | 3872 | 6137 | 12861 | 2178 | 1724 / 2804 (455) | 2177 / 4129 (1165) | 1850 / 4103 (939) | 1798 / 3448 (481) |
| edge | request_ms `/world/act` | ms | 521 | 7 | 15 | 20 | 33 | 63 | 8.737 | 7 / 13 (40) | 8 / 30 (173) | 6 / 16 (190) | 6 / 12 (118) |
| edge | request_ms `/world/messages` | ms | 59 | 0 | 2 | 5 | 7 | 7 | 0.576 | 0 / 1 (9) | 0 / 6 (16) | 0 / 2 (31) | 0 / 0 (3) |
| edge | request_ms `/world/rules` | ms | 116 | 0 | 7 | 9 | 14 | 15 | 1.672 | 0 / 7 (23) | 1 / 13 (45) | 0 / 8 (30) | 0 / 9 (18) |
| edge | request_ms `/world/view` | ms | 1161 | 0 | 6 | 11 | 22 | 41 | 1.912 | 0 / 3 (193) | 1 / 16 (390) | 0 / 9 (397) | 0 / 6 (181) |
| edge | request_ms `/world/wait` | ms | 1691 | 556 | 8003 | 8005 | 8012 | 19244 | 2704 | 3388 / 8005 (241) | 349 / 8007 (647) | 14 / 8004 (531) | 1474 / 8004 (272) |
| gateway | admission_ms | ms | 3040 | 6 | 10 | 13 | 24 | 76 | 6.963 | 5 / 9 (455) | 6 / 20 (1165) | 6 / 12 (939) | 5 / 9 (481) |
| gateway | cached_tokens | tokens | 3040 | 15431 | 28721 | 36544 | 52819 | 64861 | 17522 | 11426 / 17172 (455) | 16135 / 27890 (1165) | 20981 / 49571 (939) | 13685 / 22906 (481) |
| gateway | input_tokens | tokens | 3040 | 15726 | 28974 | 37087 | 53351 | 65775 | 17955 | 11612 / 17404 (455) | 16407 / 28057 (1165) | 21340 / 50495 (939) | 13924 / 23136 (481) |
| gateway | model_rtt_ms | ms | 3040 | 1923 | 3049 | 3826 | 6135 | 12803 | 2158 | 1703 / 2791 (455) | 2141 / 4112 (1165) | 1842 / 4103 (939) | 1782 / 3418 (481) |
| gateway | output_tokens | tokens | 3040 | 64 | 129 | 198 | 409 | 768 | 82.3 | 69 / 154 (455) | 61 / 185 (1165) | 66 / 247 (939) | 62 / 191 (481) |
| orchestrator | first_ready_to_open | ms | 5 | 1125 | 11962 | 11962 | 11962 | 11962 | 3251 | 1125 / 1125 (1) | 11962 / 11962 (1) | 456 / 1752 (2) | 962 / 962 (1) |
| orchestrator | last_ready_to_open | ms | 5 | 142 | 171 | 171 | 171 | 171 | 132.4 | 142 / 142 (1) | 124 / 124 (1) | 57 / 168 (2) | 171 / 171 (1) |
| run | acts | acts | 5 | 118 | 173 | 173 | 173 | 173 | 104.2 | 40 / 40 (1) | 173 / 173 (1) | 54 / 136 (2) | 118 / 118 (1) |
| run | calls | calls | 5 | 477 | 1165 | 1165 | 1165 | 1165 | 608 | 455 / 455 (1) | 1165 / 1165 (1) | 462 / 477 (2) | 481 / 481 (1) |
| run | wall_ms | ms | 5 | 323756 | 335232 | 335232 | 335232 | 335232 | 324758 | 319218 / 319218 (1) | 335232 / 335232 (1) | 312904 / 332680 (2) | 323756 / 323756 (1) |
| vm | boot_ms | ms | 37 | 5160 | 9700 | 9970 | 14290 | 14290 | 5604 | 4800 / 9780 (6) | 5160 / 9700 (15) | 4700 / 14290 (10) | 4560 / 9970 (6) |
| vm | guest_ready_ms | ms | 37 | 283 | 303 | 308 | 311 | 311 | 287.2 | 281 / 307 (6) | 282 / 308 (15) | 283 / 311 (10) | 283 / 293 (6) |
| vm | host_ready_ms | ms | 37 | 12428 | 22529 | 23260 | 23703 | 23703 | 14697 | 12637 / 13227 (6) | 12099 / 22529 (15) | 7218 / 23703 (10) | 12135 / 12584 (6) |
| vm | runner_exit_ms | ms | 37 | 303837 | 315891 | 316913 | 318702 | 318702 | 304991 | 302128 / 303096 (6) | 314169 / 318702 (15) | 303328 / 305357 (10) | 303653 / 308378 (6) |
| vm | runner_start_ms | ms | 37 | 5 | 20 | 30 | 32 | 32 | 8.784 | 5 / 32 (6) | 4 / 19 (15) | 4 / 30 (10) | 5 / 18 (6) |
| vm | start_ms | ms | 37 | 11612 | 22363 | 23137 | 23695 | 23695 | 12414 | 12390 / 13079 (6) | 10909 / 11926 (15) | 6977 / 23695 (10) | 11917 / 12356 (6) |
| vm | start_wait_ms | ms | 37 | 1 | 10984 | 11613 | 11748 | 11748 | 2101 | 1 / 2 (6) | 2 / 11748 (15) | 1 / 2 (10) | 0 / 2 (6) |
| vm | stopped_ms | ms | 37 | 329170 | 332691 | 332946 | 333229 | 333229 | 324632 | 316584 / 317229 (6) | 331718 / 333229 (15) | 312072 / 329568 (10) | 321529 / 322029 (6) |
| vm | teardown_ms | ms | 37 | 3785 | 6627 | 7975 | 54233 | 54233 | 5231 | 1983 / 54233 (6) | 4690 / 7975 (15) | 2408 / 3785 (10) | 5936 / 6627 (6) |
| world | act_p50_ms | ms | 275 | 6.771 | 14.9 | 18.3 | 41.3 | 58.2 | 8.863 | 6.496 / 14.9 (34) | 8.201 / 30.8 (72) | 6.989 / 17 (111) | 6.015 / 10.5 (58) |
| world | act_p95_ms | ms | 275 | 7.628 | 17 | 20.7 | 41.3 | 58.2 | 9.771 | 6.526 / 14.9 (34) | 10.2 / 30.8 (72) | 7.431 / 18.4 (111) | 6.665 / 14.4 (58) |
| world | loop_lag_p95_ms | ms | 803 | 5.008 | 9.686 | 10 | 12.8 | 24.9 | 5.214 | 4.414 / 6.449 (158) | 5.012 / 7.545 (166) | 6.58 / 11.7 (319) | 4.169 / 5.33 (160) |
| world | requests_per_s | 1/s | 803 | 2 | 4.5 | 6 | 8 | 29.8 | 2.206 | 1 / 3.5 (158) | 3.5 / 7 (166) | 2 / 4 (319) | 1.5 / 4 (160) |

What it shows: guest boot (p50 5.2 s) is under half of host `start_ms` (p50 11.6 s), so
most of the start is outside the guest; one `nanocodex-5-live` run started in 23 s against
7 s for the other. At 15 agents seven of the 15 starts waited 10.5 to 11.7 s for a start permit
(`start_wait_ms`; every other start waited at most 2 ms), which is most of that run's
`first_ready_to_open` (12 s); `last_ready_to_open` stays near 0.1 s everywhere. Model round trips dominate everything the
platform adds: `model_rtt_ms` p50 1.9 s (receipt to settle) against `admission_ms` p50 6 ms and
`/world/act` p50 7 ms. Teardown is 2 to 8 s per sandbox, with one 54 s outlier in
`market-6`: agent-3's runner exited at 250 s, before the close, and its sandbox was
stopped with the others at the endgame.
