# Native runtime inventory and probe reservations

Status: PF-01 input to A14 review, 2026-10-16, audited against OpenSwarm
`5adc13f`. This source inventory proposes instrumentation locations. It defines no
wire records and proves no measured coverage. A14 owns the accepted record contract;
[consumer requirements](requirements.md) and the
coordination register
own acceptance and handoffs.

## Host ownership

The native [descriptor](../../../rust/bin/openswarm/src/native/descriptor.rs)
registers five service roles and two session roles. The
[unit renderer](../../../rust/bin/openswarm/src/native/register.rs) determines their
users, limits and dependencies. Runtime census must read back the rendered units
and actual membership rather than infer ownership from a diagram.

| Entity | Process, task or thread ownership | Accounting owner |
| --- | --- | --- |
| Native controller | `openswarm run --deployment <deployment>` in a coordinator SSH session. No controller systemd service unit. | Coordinator `user-<uid>.slice`; record the controller PID separately because the slice includes every session of that UID. |
| Observer session | Observer UID sessions, when present. No observer service unit. | Observer `user-<uid>.slice`, with the same session-contamination check. |
| Lifecycle helper | One root `openswarm-lifecycle-helper` process; Tokio control/stop, machine-facts and console tasks, blocking preparation work. | Helper service within `openswarm-<run>-helper.slice`. |
| Root relays | Per-VM Tokio accept loops and connection tasks inside the helper, implemented by [`relay`](../../../rust/crates/openswarm-sandbox/src/firecracker.rs). Agent relays admit multiple connections; world relays admit one connection for their lifetime. | Helper process/cgroup. Per-relay startup, bytes, connections and durations; no separate process RSS. |
| Edge | One role process, per-slot listeners and connection tasks; bounded access-log writer task. | Edge service/role slice. |
| World service | One role process; async API tasks, dedicated `openswarm-engine` OS thread and guest RPC adapter. Arbitrary environment code executes in the world guest. | World service/role slice, including its engine thread. |
| Gateway | One role process; upstream-call tasks, `ledger` writer thread, optional `bodies-jsonl` and `calls-jsonl` writer threads. | Gateway service/role slice. Writer threads are component attribution, not extra services. |
| Witness | One role process with connection tasks and blocking journal/replay work. Replay verification is not a second host service. | Witness service/role slice. |
| Each agent, live-world and replay-world VMM | Jailer launch, Firecracker process and its threads. [`pit.rs`](../../../rust/crates/openswarm-sandbox/src/firecracker/pit.rs) identifies and moves the VM's KVM PIT kernel task into the VM cgroup. | Actual `/sys/fs/cgroup/firecracker/<jail-id>` leaf from [`FcSandbox::cgroup`](../../../rust/crates/openswarm-sandbox/src/firecracker.rs), including PIT after verified placement. |
| Setup and teardown commands | Bootstrap, registration, SSH, staging, namespace utilities and other transient children. They are not all controller or helper children. | Actual PID/cgroup readback and phase attribution. |
| Collector and provider | Existing collector and HTTP/SSE provider implementations. They are absent from the current five-role native service list. | Native units, UIDs, placement and readiness remain archive handoff requirements; no unit name or process count is assumed. |

The five services use `openswarm-<run>-<role>.service` inside the corresponding
role slice. The world requires Witness; edge requires world and gateway; helper
requires edge. These are process-start dependencies, not application-readiness
proofs: the [service template](../../../native/units/service.service.in) uses
`Type=simple`. VMM leaves are separate from this service-slice tree and session
slices in the implementation. The comment in `run.slice.in` is not evidence that
VMMs belong beneath the run slice.

## Guest ownership

Every VMM needs a separate host resource series and a guest inventory. Agent VMs
persist across the three baseline episodes; an episode is not another VM.

| Entity | Ownership and boundary |
| --- | --- |
| Agent `swarm-init` | Trusted root PID 1, facts/control/probe/output/reaper threads. Its process includes the guest forwarder. |
| Guest forwarder | [`forward.rs`](../../../rust/guest/swarm-init/src/forward.rs) starts a loopback accept thread and connection/copy threads inside `swarm-init`. Record listener readiness, connection lifetime, active/refused counts and bytes; no independent process RSS. |
| Agent runner | `swarm run`, UID 1001, in guest `runner` cgroup. It orchestrates episodes through init control; init owns client creation and authoritative episode facts. |
| Each episode client | Init launches the pinned client as UID 1000 in `episode-N`; descendants inherit that leaf. Census the actual process tree, including short-lived children. Init's output/supervisor threads remain outside the episode leaf. |
| Live environment | Separate VM with `swarm-init` and a pinned Python world-program child as UID 1000 in guest `world` cgroup. Its stdio uses the vsock world relay directly. No agent runner or HTTP forwarder. |
| Replay environment | Fresh VM identity and the same init/world-program layout, started after seal. Its resource/lifecycle series remains separate from the live environment. |

Sources: [init](../../../rust/guest/swarm-init/src/main.rs),
[runner](../../../rust/guest/swarm/src/runner.rs),
[episode supervision](../../../rust/guest/swarm-init/src/episode.rs),
[world launch](../../../rust/guest/swarm-init/src/world.rs), and
[guest cgroups](../../../rust/guest/swarm-init/src/cgroup.rs).
On a native Firecracker guest, init stays at the cgroup root. The `init/` leaf is a
conditional evacuation path for roots that reject controller activation with
`EBUSY`; it is not a guaranteed native leaf. Terminal episode CPU and memory-peak
facts already exist, but do not establish continuous per-process or per-VM sampling.

## Startup and lifecycle boundaries

Each entity needs requested, process/task/listener started, usable, first useful
work and terminal markers where applicable. Failed, missing and not-applicable
markers remain explicit. A single generic `ready` duration would merge different
contracts.

1. **Full setup:** retain preflight, connect, host probe, admission, transfer,
   prepare, register, egress check, execute, export and close boundaries from the
   [host workflow](../../../host/oswhost/workflow.py). Include kit verification,
   registration/service startup and template preparation. Report reuse/caches and
   pre-existing service incarnations explicitly; setup cost cannot disappear into
   a prewarmed score.
2. **Helper startup:** [`daemon.rs`](../../../rust/crates/openswarm-lifecycle/src/daemon.rs)
   opens retained state and builds configured templates before binding control and
   stop sockets. Separate process start, recovery, template build and socket usable.
3. **Cold VM:** measure admission/permit queue, claim, netns, asset staging, PIT
   creation lock, jailer/VMM start, confinement/readback, facts connection, guest
   init/probes and durable accepted Ready. Keep root receipt commit time separate
   from guest execution time.
4. **Warm agent VM:** measure template build/seal once, then each clone's staging,
   VMM restore/resume, fresh-generation bind, relay attachment, launches, probes
   and durable Ready. Templates never emit Ready. The guest's original init clock
   begins before template wait, so existing `Timing { ready, ms }` is not by itself
   a restore-to-Ready interval. Reserve bind-local markers; never subtract unrelated
   guest and host clocks. See [template wait](../../../rust/guest/swarm-init/src/template_wait.rs)
   and [fact validation](../../../rust/crates/openswarm-lifecycle/src/server.rs).
5. **Agent usable:** init starts forwarder and runner, completes runner handshake
   and probes, then emits Ready. Episodes start afterwards. Measure each episode's
   requested, exec-confirmed, first action/model call and completion/cleanup markers.
6. **World usable:** [`world.rs`](../../../rust/guest/swarm-init/src/world.rs)
   emits `Fact::Ready` before vsock connect, creation of the world leaf and Python
   spawn. This is preflight readiness, not program/RPC readiness. The
   [host world service](../../../rust/crates/openswarm-world/src/lib.rs) likewise
   announces bound sockets before accepting the guest and completing engine
   construction/`hello`. Preserve both existing semantics. Add distinct program
   exec, RPC connection/`hello` complete and API-serving markers.
7. **Cohort and shutdown:** the [controller](../../../rust/bin/openswarm/src/native/controller.rs)
   starts the live world before bounded parallel agent STARTs, then waits for the
   cohort's accepted Ready facts. After seal it starts replay, waits for replay
   Ready or a terminal failure/deadline before live STOP, and later stops replay
   separately. Capture overlap, drain, receipt commit, replay verdict and final
   cleanup readback. External supervisor launch-to-cohort-Ready and first-useful-work
   remain separate measurements.

Existing [startup timing extraction](../../../host/oswhost/timings.py) is diagnostic:
some inputs are optional, and controller times use wall clock. It cannot substitute
for complete monotonic observations or authoritative Ready evidence.

## Resource accounting and bandwidth

Host totals and nonoverlapping cgroup leaves are separate views. Never sum a parent
with its children. Service slices, session slices and VMM leaves need their actual
ancestry and membership, not one assumed run parent. Include PIT attribution and
short-lived processes; retain unattributed kernel/background usage as a residual.
Guest CPU/memory is a nested drilldown, not an addition to host VMM totals.

Each series needs effective CPU quota/cpuset, CPU time and throttling, memory
current/peak and available anon/file breakdown, process counts, disk I/O and
pressure. CPU cores used derives from CPU-time delta divided by elapsed time;
percent labels state their denominator. Counter resets, exited entities, unavailable
controllers and missed samples cannot become zeros. PID/TID start identity prevents
reuse from joining unrelated processes. Async task elapsed time is not CPU time;
thread CPU can be attributed separately, but threads share process memory.

Measure external NIC TX/RX rates and cumulative bytes independently, by phase.
Exclude loopback/vsock from the external total. Relay payload bytes, TLS upstream
wire bytes and interface counters have different scopes and are not summed.
Attribute model traffic, Data API/SSH reads, archive traffic and background traffic
where supported; retain an explicit unattributed remainder. Provider internals
remain outside observation.

Archive packing/compression/upload and retries on the benchmark host are measured
through the archive-idle boundary. Remote archiver ingestion, storage/query and
network costs belong to the archiver machine. External evaluator, downloads and
reader fixtures belong to their own machine. They must not inflate benchmark-host
CPU or memory. Required durability remains enabled during overhead comparisons.

## Reserved probe locations

These are proposed code locations, not exclusive file reservations or new output
files. Mutual file ownership is not yet agreed: registration and service/world/
Witness files overlap archive A9/A11 work. Probe implementation requires that
coordination and accepted A14 records. Identity joins consume archive-owned A11.
Producers must preserve byte flow, bounded work and security/durability behavior.

| Source location | Intended observations |
| --- | --- |
| [`native/controller.rs`](../../../rust/bin/openswarm/src/native/controller.rs), [`native/register.rs`](../../../rust/bin/openswarm/src/native/register.rs), [`bootstrap.sh`](../../../native/bootstrap.sh) | Phase/start dispatch and replies, cohort/readback boundaries, rendered-unit census, startup/stop failures. |
| [`lifecycle/native.rs`](../../../rust/crates/openswarm-lifecycle/src/native.rs), [`server.rs`](../../../rust/crates/openswarm-lifecycle/src/server.rs), [`store.rs`](../../../rust/crates/openswarm-lifecycle/src/store.rs) | Admission, queue/permit and facts publication; receipt queue, write/sync/rename durations and retained failure. Ready is visible only after receipt retention completes. |
| [`sandbox/firecracker.rs`](../../../rust/crates/openswarm-sandbox/src/firecracker.rs), [`pit.rs`](../../../rust/crates/openswarm-sandbox/src/firecracker/pit.rs) | Cold/restore stages, relay readiness/connections/bytes, VMM/PIT/cgroup identity, console recording and cleanup. |
| [`swarm-init/main.rs`](../../../rust/guest/swarm-init/src/main.rs), [`forward.rs`](../../../rust/guest/swarm-init/src/forward.rs), [`episode.rs`](../../../rust/guest/swarm-init/src/episode.rs), [`world.rs`](../../../rust/guest/swarm-init/src/world.rs) | Guest and component startup, fresh warm bind, episode/process boundaries, forwarder activity, world program exec and guest-local resources. |
| [`swarm/benchmark.rs`](../../../rust/guest/swarm/src/benchmark.rs) | Caller-observed model and action E2E, including returned response; decision/work identity and explicit intentional pacing. Guest timing is attribution, not sole acceptance evidence. |
| [`edge/lib.rs`](../../../rust/crates/openswarm-edge/src/lib.rs), [`world/core.rs`](../../../rust/crates/openswarm-world/src/core.rs) | Authenticated edge forwarding, queue/dispatch, park/wake, response completion and access-log cost. |
| [`world-guest/lib.rs`](../../../rust/crates/openswarm-world-guest/src/lib.rs), [`world-transport/program.rs`](../../../rust/crates/openswarm-world-transport/src/program.rs), [`SDK world.py`](../../../rust/py/openswarm/src/openswarm/world.py) | RPC/codec/transport and environment computation intervals, byte counts and terminal errors. Transport/encoding changes require measurements first. |
| [`gateway/server.rs`](../../../rust/crates/openswarm-gateway/src/server.rs), [`ledger.rs`](../../../rust/crates/openswarm-gateway/src/ledger.rs) | Gateway/upstream E2E, first/last byte, queue/accounting/settlement and required ledger versus optional logging/body costs. |
| [`witness/serve.rs`](../../../rust/crates/openswarm-witness/src/serve.rs), [`evidence.rs`](../../../rust/crates/openswarm-witness/src/evidence.rs) | Journal queue/write/sync and replay work. Observation only; paused RM-0004 semantics are unchanged. |
| [`collector/lib.rs`](../../../rust/crates/openswarm-collector/src/lib.rs), [`provider/lib.rs`](../../../rust/crates/openswarm-provider/src/lib.rs) | File lag, normalization/commit, read/SSE/backpressure/reconnect cost. Native adapters/units and A15 projections remain archive-owned. |
| [`host/workflow.py`](../../../host/oswhost/workflow.py), performance supervisor | External phase boundaries and machine census/sampling adapters; archive adapters selected after handoff. No general native continuous resource sampler is established by this audit. |

## Rendered-kit census and open handoffs

The concrete manifest must enumerate every expected and observed entity, including
templates, live/replay VMs, episodes, component instances and transient setup work.
Record host/boot/lease generation, run/attempt, kit/binary/image pins, VM handle and
recipe, guest incarnation, PID/TID start identity, cgroup path/identity/ancestry,
limits, startup boundary coverage and clock domain. Sample from before startup
through exit/cleanup; record missing coverage and terminal capture failures.

Include collector/provider and archive workers after their actual native units
land, plus installed exporters, metrics stores and supervisor/reader overhead.
The host workflow can export an optional Prometheus snapshot on suitably baked
hosts; its existence does not prove the required per-entity coverage. Census must
distinguish absent services from services whose measurements are unimplemented.

A14 joint acceptance must settle resource sampling cadence/bounds, clock joins,
startup/RPC markers and missing-evidence behavior. Archive handoffs must supply
the native collector/provider ownership, final file paths/projections, remote
archiver inventory and generation-bound idle/reuse evidence. Until then this
inventory supports probe design, not native performance eligibility.
