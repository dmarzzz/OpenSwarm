> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [`RUST_ADMISSION.md`](../RUST_ADMISSION.md).

# Worker memory admission

`openswarm.capacity.inspect_capacity(count)` is a read-only Linux admission
check used before creating any guests. It returns a JSON receipt or raises
`CapacityError`, whose `proof` contains the available refusal details. The pure
`calculate_capacity` function exposes the same arithmetic for tests and planning.

The pinned mock deployment uses these simultaneous budgets:

| Component | MiB | Enforcement |
| --- | ---: | --- |
| Each guest VMM | 768 | Provider cgroup hard cap, including its 512 MiB guest allocation |
| LiteLLM proxy | 1024 | Existing systemd cgroup, read back before admission |
| Local mock provider | 1024 | Separate existing systemd cgroup, read back before admission |
| Five OpenSwarm service roles combined | 3840 | Shared parent cgroup; each role also has a 768 MiB leaf cap |
| PostgreSQL | 1024 | Required systemd cgroup hard cap, read back before admission |
| Kernel, privileged orchestrator and other host work | 2048 | Reserved headroom; not an enforced cgroup cap |

The service roles are world, edge, runner, recorder and scorer. The aggregate
parent is `/sys/fs/cgroup/openswarm-services`, with zero swap, group OOM handling,
five CPU cores and 640 PIDs as additional aggregate limits. The parent has no
direct processes and is never delegated to service UIDs. `ServiceProcess`
creates/configures it while empty, verifies existing active limits without
changing them, and includes both leaf and aggregate readbacks in every startup
record before sending launch data. An existing parent at admission must be empty
and already have the required memory/swap caps. A new parent's receipt labels
its cap as pending until the first service startup enforces and verifies it.

Proxy, mock and PostgreSQL must each be active with an actual 1 GiB
`memory.max` and zero `memory.swap.max`; an unlimited or different cap is refused.
Provision these settings in the worker's systemd profile before running the
check. Inspection does not silently change a running service's resource limits.
The native mock provisioning script supplies the two model service memory caps;
the worker profile must also set their swap limits and PostgreSQL's limits.

The total is `agents × 768 + 8960` MiB: 11,264 MiB (11 GiB) for three guests and
47,360 MiB (46.25 GiB) for fifty. A 4 GiB host therefore fails even though the
earlier three-guest smoke completed at its observed usage. That smoke established
behavior and teardown, not worst-case capacity admission. A 64 GiB worker has
room for fifty under this budget only if its current headroom check also passes.

Guest-world orchestration must instead use `inspect_guest_world_capacity(agents)`.
This reserves two additional 768 MiB VMM caps, one for the live world and one for
independent replay, even if the orchestrator later runs them sequentially. The
pure calculation takes `world_guests=2`; a one-VM world reservation is refused.
Fifty agents plus these two world guests require 48,896 MiB (47.75 GiB). The
built-in world path keeps its existing zero-extra-guest default.

Admission requires the total budget to fit `MemTotal`. It separately requires
`MemAvailable` to cover that budget minus current anonymous memory already
charged to the modeled persistent service cgroups. It does not subtract their
whole `memory.current`: file cache can already contribute to `MemAvailable`, so
crediting it twice would hide competing workloads. Existing populated OpenSwarm
service cohorts are refused rather than silently sharing a previous run.

The reserves are conservative policy choices, not measured worst-case bounds.
On the original Ubuntu 24.04 test worker after the mock proofs, PostgreSQL's
cgroup reported 70,246,400 current bytes and 123,637,760 peak bytes, while the proxy
reported 722,137,088 current bytes and 807,952,384 peak bytes under its 1 GiB cap.
PostgreSQL was then uncapped; that configuration now fails strict admission.
These diagnostic samples justify leaving substantial headroom but do not
predict fifty-agent performance. The kernel/orchestrator reserve, system activity
after inspection, and root-operated configuration changes mean admission cannot
guarantee the host will never OOM. Per-role and parent OOM events remain failures
requiring the normal conservative accounting and cleanup path.
