> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: the Rust gateway: [`GATEWAY.md`](../../rust/docs/GATEWAY.md) and [`RUST_ACCOUNTING.md`](../RUST_ACCOUNTING.md).

# Unprivileged participant runner

The supervisor owns every admitted `GuestRuntime` and passes those objects to
`RuntimeBroker`. The participant worker runs separately as UID/GID 65015. It
reads the world through `WorldRemote` and executes episodes through a synchronous
`RuntimeRemote`, adapted by the existing cancellation-safe `GuestExecutor`.
Guest control handles, provider objects and VMM privileges remain with root.

```python
broker = RuntimeBroker(socket_path, runtimes_by_agent, root_evidence,
                       policy=Policy(max_episodes=1, output_bytes=65536))
# Store broker in supervisor cleanup ownership before awaiting start().
await broker.start()
# Start runner via ServiceProcess, then open the world from the root supervisor.
# After runner terminal/exit, compare broker.summary() with runner results.
# During cleanup: stop runner service cohort first, then:
await broker.close()
# Root continues world/accounting/recording/scoring and final VMM teardown.
```

`broker.summary()` returns an independent root-owned snapshot for each agent:
`started`, `completed`, `failed`, `busy`, `active`, `stopped`, and `last`.
`last` contains the root episode ID, cohort proof, outcome, truncation flag and
stdout/stderr byte counts and SHA-256 hashes. `completed` advances only after
both raw output files and the root finish event are durable. The supervisor
checks this result after worker exit; a worker's success message alone is not
an episode completion certificate.

The Unix socket accepts kernel UID 65015 only, before reading a frame. The
client requires socket ownership and kernel peer UID 0, with trusted root-owned
ancestors. Neither a JSON identity nor a file permission bit grants authority.
There are exactly four operations: START, POLL, FINISH and STOP. Agent names
must be in the root-supplied mapping; episode IDs must belong to that agent's
active root handle. START delegates to the existing runtime admission and
launch validation, with additional root episode/deadline/output policy caps.
There is no host exec, arbitrary filename, object traversal, file collection,
network provisioning, preflight or provider API in the protocol.

Requests are at most 128 KiB and responses at most 1,500 KiB. Output is base64,
with at most 1 MiB decoded stdout plus stderr. JSON node/text limits are explicit.
Connections are bounded (128 by default), initial frames have a two-second
deadline, and write/close waits are bounded. One operation per agent may run;
concurrent requests are refused rather than queued indefinitely. Runtime calls
have a 30-second broker deadline. On failure/timeout, root kills the owned VMM
to break control I/O and drains the dispatched thread before proceeding. The
client's total response deadline is 60 seconds. These controls rely on the
existing bounded GuestRuntime/provider operations, not cancellation of Python
threads.

Runtime ownership exists before dispatch, including when START's reply is
lost. A client disconnect during a call drains it and stops that agent's
cohort. Root FINISH retains opaque raw stdout/stderr and the trusted outcome
before responding. Repeating FINISH for the last completed ID returns already
retained bytes; it cannot run collection twice. No START is automatically
retried. A disconnected client cannot prove cleanup by itself: the root
supervisor must always stop the runner, close/drain the broker and finish guest
teardown. Normal broker close stops cohorts; it kills a VMM only when guest
control fails. The runner's provider-shaped fallback can only issue another
owned STOP; it has no VMM-kill authority and cannot claim death if the broker
is unavailable.

`runner_worker.main()` consumes one bounded stdin launch record with exact keys:
`protocol="openswarm.runner-worker.v1"`, `world_socket`, `world_uid`,
`broker_socket`, `participants=[{agent, edge_address, edge_port}]`,
`policy={max_episodes, episode_seconds, output_bytes}`, `model`, `evidence_dir`,
and `open_world`. It emits `runner-service-ready` and `runner-service-terminal`.
The worker writes its own private `RunEvidence`, including copies of the root
retained output. It does not parse guest stdout for scores or runtime facts.

Production orchestration uses `open_world=false` and grants the runner only its
world agent scope. `open_world=true` is an explicit launch request that also
requires the world's independently configured administrative capability; that
existing capability is broader than opening alone. The normal supervisor
opens the world after runner readiness and owns finish/accounting/recording.
SIGTERM, a failed participant or cancellation cancels and drains active
executors; parent cleanup remains mandatory after any worker exit.

Focused tests use actual Unix sockets with scripted control fixtures and cover
UID/path denial, arbitrary-operation rejection, lost START, output preservation,
retention failure, full-size base64 responses, operation timeout/drain, episode
caps and an observer-only world worker. `openswarm.broker_smoke` runs the split
Linux proof with a real world process at UID65010 and runner process at UID65015,
the production service cgroup wrapper, and a root-owned **scripted control
stand-in**. It tests IPC/process authority, not Firecracker or model behavior;
real guest acceptance comes from the integrated one-box run.

The Linux proof passed in `.runs/linux-broker/attempt-04.json`, with exact owned
module hashes, UID65015 runner completion, UID65014 denial, forbidden
operation/agent/private-evidence denials, lost START followed by STOP, identical
root/runner output bytes, and both service cgroups removed. Thirty-four focused
broker/worker/executor tests passed, including a nonreading client that cannot
hold shutdown indefinitely. Host service processes retain no active Linux
capabilities and have no-new-privs; this proof does not claim a host seccomp
profile (readback reports `Seccomp: 0`).
