> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [`RUST_SERVICE_COMPOSITION.md`](../RUST_SERVICE_COMPOSITION.md).

# Local service identity boundary

`WorldService` owns the sequencer and journal in a separate process. `WorldRemote`
uses one request per local Unix connection and authenticates the server's kernel
UID. The service authenticates the caller before reading its JSON frame. On Linux
this uses [`SO_PEERCRED`](https://man7.org/linux/man-pages/man7/unix.7.html), whose
credentials come from the kernel at connection time. macOS tests use `getpeereid`.
This protocol does not authenticate cross-box network traffic.

The supervisor grants each caller UID an explicit agent set and a separate
administrative capability. Agent-scoped view/action/message/wait calls cannot
name an agent outside that set. Open, tick and finish require administration.
Health, rules and describe are available only to callers admitted by UID. A
client-side `agent_set` is not the authority; the world service checks its own
mapping on every operation. Guest-facing identity still belongs to the edge.

Socket ancestors must belong to root or the world owner and must not be writable
by another UID; the OS sticky temporary root is a narrow exception. The socket
is mode 0666 so assigned service UIDs can reach it, but socket credentials enforce
access. Existing sockets are never replaced. Operators should use a fresh owned
run directory and clean up only their own closed service socket.

Requests are limited to 16 KiB and responses to 1 MiB. The first complete line
must arrive within two seconds, dispatch is bounded to 30 seconds, and replies
have a bounded drain. A service-wide connection cap also covers partial frames;
a caller UID may hold at most 128 admitted connections. Extra input or disconnect
abandons the single request and cancels a blocked wait. A lost action response
can mean an unknown outcome. `WorldRemote` never retries actions automatically.
Stopping the listener or removing its pathname yields `RunClosed`; the edge
returns HTTP 409. An interrupted world cannot acquire a completed journal merely
because its worker exited.

## Linux verification

`python -m openswarm.service_smoke` is a root-operated proof against the explicitly
provisioned nonlogin accounts and directories. It does not create users, install
dependencies, launch guests, call models, or alter firewall rules. It uses
[`Popen(user=..., group=..., extra_groups=[])`](https://docs.python.org/3/library/subprocess.html#subprocess.Popen)
and a trusted child wrapper that applies
[`no_new_privs`](https://docs.kernel.org/userspace-api/no_new_privs.html).
The parent reads each live child's `/proc/<pid>/status` before allowing it to run.
The wrapper is a smoke-test supervisor; `service_worker` does not set this flag
on its own. A production supervisor must apply the same required process policy.

The passing Linux receipt `.runs/linux-services/attempt-03.json` records:

| Service | UID/GID | Observed authority |
| --- | --- | --- |
| World | 65010 | Journal ownership and sequencer |
| Edge | 65011 | Only `box/a`; no administration or journal write |
| Runner | 65015 | Open and finish with explicit administrative grant |
| Scorer | 65014 | No world RPC; replay of a completed root-copied recording |

Every real/effective/saved/filesystem UID and GID matched its assignment; groups
were empty; inheritable, permitted, effective and ambient capabilities were zero;
`NoNewPrivs=1`. The capability bounding set was retained and `Seccomp=0`, both
recorded explicitly. This result proves local Unix identity and capability
routing; it does not claim a sandbox or egress confinement for these host services.
Those require the separate host/runtime controls.

The production `edge_worker` and `service_worker` ran as distinct Linux UIDs.
The real HTTP edge performed one accepted action through the world process.
Attempts to view/act as `box/b`, administer the world from the edge UID, write its
journal, or use world RPC from the scorer UID were denied. The runner finished
the world; a separate scorer process replayed exactly three inputs and nine
events with zero mismatches. After listener shutdown and pathname removal,
requests failed closed and the input bytes did not change. All spawned processes
were reaped. The smoke supervisor retains bounded stderr, including ordinary
MCP startup/shutdown INFO messages, and rejects tracebacks or unsuccessful exits.
Attempt 01 used a smoke-specific edge wrapper; attempt 02 is retained as a failed
proof because that wrapper incorrectly required empty stderr from the production
edge. Attempt 03 uses the real worker and retains its logs. The receipt includes source hashes, kernel version, process status,
authorization outcomes, evidence digests and replay results. The source-only
unit suite separately tests transport bounds, cancellation and retained-authority
rejection; mocked status values alone do not provide this Linux proof.

## Production service cohorts

`ServiceProcess` launches the fixed world, edge, recorder, scorer and runner
roles under their assigned UIDs. The trusted child sets `NoNewPrivs`, disables
core dumps and applies process limits, reports readiness, then blocks on its
private launch pipe. Before sending configuration or credentials, the parent
attaches it to a fresh root-owned cgroup under `/sys/fs/cgroup/openswarm-services`
and reads back one CPU, 768 MiB memory, zero swap, group OOM handling and 128 PIDs.
Neither that leaf nor its ancestors are delegated to the service UID. The shared
parent caps all five roles at 3840 MiB with zero swap, five CPU cores and 640 PIDs;
each startup records both levels. The separate [capacity admission](CAPACITY.md)
also budgets proxy, mock, PostgreSQL and host overhead before any guest starts.

The supervisor retains each handle before startup awaits, including failed
starts. Graceful signals use a pidfd for the original leader. Cleanup always
uses the owned `cgroup.kill`, requires both `populated=0` and an empty process
list, reaps the leader and bounds pipe draining before removing the leaf. A dead
leader alone is insufficient. Failed cleanup retains the handle and must keep
the host egress fence in place. A successful service `finish()` also rejects
unexpected surviving descendants.

The opt-in Linux tests in `tests/test_service_cgroup.py` passed with a real
UID 65014 descendant that called `setsid()` and held stdout after its leader
exited. The full cgroup was killed and removed; the measured cleanup was about
23 ms in that run. A separate real startup test verified UID/GID, zero active
capabilities, `NoNewPrivs=1` and cgroup limits before worker admission. The
receipt is `.runs/model-integration/service-cgroup-native.log`. These tests use
no network or model calls; they do not replace a complete episode validation.
