# On-host observer reader profile

Dated measurements and source-pinned execution evidence belong in `notes/LOG.md`.

The profile measures the existing Python progress reader and optional metrics
exporter against synthetic histories. It measures reader scaling, not latency
or throughput interference with an executing swarm. Native required capture,
collector finalization and live SSH viewing have separate costs.

## Sources and scope

The command requires explicit paths and SHA-256 pins for
[`deploy.py`](../../../host/oswhost/deploy.py) and the external
`scripts/openswarm_cloud/metrics/exporter.py`. The reviewed external source is
commit `b7a7d988c3e3ba19c26097bb0560c55d4402d941` in `openswarm-cloud`; exporter
SHA-256 is `fb6e9b4ea30f229c7a7e0c69fdec17c59ea94ea2d861e480f95ae7f1b779e474`.
The exact source bytes and harness are copied into the exclusive output directory.
The harness extracts the literal `PROGRESS` program without importing deployment
code. The exporter module is imported without starting its HTTP server.

Only the progress run root, checkpoint directory and synthetic wall timestamp,
and the exporter's `BASE`, are redirected. Both readers see the same synthetic
event, spend, lifecycle, activity and helper receipt bytes. No provider keys,
network listener, live run directories, agents or model requests are involved.
The exporter's existing `pgrep` census remains active and must find zero
Firecracker processes. This is an additional check, not proof that a host is
otherwise idle; the operator must reserve a quiescent host.

The exporter is installed by `openswarm-cloud bake` unless `--no-metrics` is
selected. It is not installed by ordinary OpenSwarm setup or by cloud `up`
alone. A selected baked image may carry it. Its presence on a particular host
requires a service/process readback; this harness does not claim it was enabled
in earlier performance trials.

## Cases

Four cases run serially: progress and exporter for small and large histories.
The larger of the event and spend journals targets 1 MiB or 24 MiB, rounded down
to a complete ten-agent batch. Every file stays below the progress reader's
32 MiB per-poll chunk. Exact bytes, records and SHA-256 hashes are retained before
and after each case. The fixture has ten running agents, two input and three
output tokens per call, one accepted message per event, and no failed calls.

Each approximately 20-second case contains an initial read, a fixed append of
100 events and 100 spend records, and unchanged polls. Progress uses three fresh
Python processes with a ten-second pause after each completed poll. Exporter
uses five calls to the same imported module at five-second scheduled starts.
The first poll starts immediately; the initial production ten-second wait is
omitted. Actual start offsets and schedule lateness are retained. There is no
overlapping scrape within this harness. All derived counts, token totals and
agent states must match the known fixture or the case fails.

Fixture creation, hashing and append writes are outside the measured reader
spans. The fixture is newly written and hashed, so the profile measures warm
page-cache behavior. It does not drop caches or claim cold disk performance.
Case output directories are exclusive, earlier failures remain, and a failed
case stops later cases. Worker process groups are owned and stopped on exit or
timeout. No process outside that group is signalled.

## Measurements and limitations

Each poll retains same-process monotonic elapsed time, `getrusage` CPU for the
reader and its reaped children, faults and scheduling switches, and Linux
`/proc/self/io` deltas. `rchar` measures read bytes including page-cache hits;
`read_bytes` measures storage reads attributed by the kernel. These are not
interchangeable. Per-process I/O counters do not establish aggregate I/O for all
descendants. The exporter's `pgrep` child CPU is included separately.

Progress has an inner program span and a whole subprocess span. The latter
includes Python startup and harness measurement overhead; its CPU is in the
parent's child-CPU fields, while parent I/O is not the child's I/O. Exporter
module import precedes the measured calls, as in its persistent service. Progress
stdout is captured in memory instead of sent over SSH. HTTP handling, SSH
transport, Prometheus scraping/storage and live rsync sender cost are excluded.

An empty measured span records counter-sampling overhead separately. No automatic
subtraction is applied: `/proc` reads and `getrusage` have cost, and short spans
can approach that floor. Fixed output and sample counts bound retention. Process
CPU and I/O scaling are descriptive; there is no swarm speedup acceptance rule.

## Invocation

Linux timing execution is separate from offline unit checks. The output parent
must already exist; the output itself must not exist.

```sh
python3 -I -B src/e2e/performance/data-pipeline/observer_profile.py --deploy-source <PINNED_DEPLOY_PY> --deploy-sha256 <DEPLOY_SHA256> --exporter-source <PINNED_EXPORTER_PY> --exporter-sha256 <EXPORTER_SHA256> --output <NEW_OWNED_OUTPUT>
```

The result retains host boot/kernel, Python and `pgrep` identities, source-copy
pins, all poll summaries, before/after fixture inventories and per-case results.
Failure evidence remains in the same owned directory. Processing after transfer
off the run host is outside this profile.
