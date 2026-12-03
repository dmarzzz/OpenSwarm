# Gateway and durable journal component profiles

The ignored release tests measure on-host capture work with synthetic inputs.
They complement the [observer readers](DESIGN.md) and [live-view sender](RSYNC.md).
Results and source-pinned execution evidence belong in `notes/LOG.md`.
The [body-writer experiment](BODY_WORKER.md) compares the encoding location with capture enabled.

## Scope and conditions

The gateway profile uses the real gateway, durable ledger and projection writers
with a local synthetic upstream and clients. It makes no paid model calls.
Response sizes are 4 KiB and 256 KiB, each at concurrency one and ten. Within
each condition, body recording runs off/on/on/off. Every arm has 16 warm-up
requests, followed by 128 scored requests. The complete matrix has 2,304 calls.
Warm-up projections drain before timing begins. Each arm owns its runtime and
fixture directory; cleanup is checked before another arm starts.

The Witness profile calls `RunJournal` directly on a real filesystem. Four arms
use one, twenty, twenty and one event per batch. Each has 16 warm-up and 128
scored input/completed-transcript/event sets, totaling 576 sets. Production
durability remains enabled: each set has three append syncs. This boundary
excludes authenticated sockets, Witness validation and mutex contention, world
programs, and sequencer scheduling.

The operator reserves a quiescent Linux host and records its boot, filesystem,
CPU/cgroup limits, tool versions, exact source and executable hashes. Builds,
other tests, readers and tracers must not overlap timing runs. Gateway sockets
require a short, owned fixture path. Witness requires an existing private owned
real-disk directory through `OPENSWARM_PROFILE_ROOT`. The explicit source and
host-receipt environment pins bind output to operator evidence; the tests do
not independently authenticate those receipts.

## Measurements and correctness

Gateway output separates first byte, complete response, drained call tasks,
ledger seal and projection drain. Every ledger call, spend record, public
dispatch/settlement pair and retained response body must reconcile exactly.
Dropped projections, truncated or mismatched bodies, incomplete accounting and
leftover fixture directories fail the profile.

Witness output retains each append latency, total scored time and seal time.
Acknowledgements, complete file bytes and sealed digests must match the known
inputs. Event batching changes events per sync, never the durability contract.

Both retain raw samples and Linux process CPU/I/O counters. Gateway CPU includes
the synthetic clients and upstream, and both include inline correctness checks.
Fixture generation, warm-up and final file verification are outside scored spans.
CPU ticks have an explicit resolution; logical read bytes include page-cache
hits and are distinct from storage reads. Snapshot overhead is retained without
automatic subtraction. These are component measurements, not live-swarm
interference, native isolation or end-to-end speedup acceptance.

## Execution

Build the two `pipeline_profile` integration-test binaries in release mode with
the pinned compiler and isolated environment from `src/docs/RUST_STANDARDS.md`.
Run each binary's exact ignored test serially with `--nocapture --test-threads=1`:
`gateway_pipeline_matrix` and `witness_journal_matrix`.

Run syscall summaries separately through `gateway_pipeline_trace_arm` with
`OPENSWARM_PROFILE_ARM=12` and `13`, then `witness_journal_trace_arm` with arm zero.
Those traces add 288 synthetic calls and 144 journal sets. Summary-only tracing
does not retain payloads. Traced timings must never be pooled with the untraced
matrix. Tracer wall-time totals across threads can overlap and do not represent
process CPU utilization. Any failed attempt remains retained and stops later
cases until its cause is understood.

Stage attribution follow-up: [body-writer experiment](BODY_ATTRIBUTION.md).

Bounded parallel preparation: [controlled comparison](BODY_POOL.md).
