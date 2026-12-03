# External trial supervisor

Status: PF-05 preparation and retention adapter, 2026-10-16. `Trial` owns durable
admission and host claims. `local.run_local` executes trusted external CLI or
fixture commands. The native adapter reuses the existing host workflow with bounded
SSH and a Linux deadline owner. Native controller activation remains closed;
cloud provisioning, destruction and the A13 archive fence are absent.

```sh
PYTHONDONTWRITEBYTECODE=1 python3 -IB -m unittest discover -s src/e2e/performance/supervisor -p 'test_*.py'
PYTHONDONTWRITEBYTECODE=1 python3 -IB src/e2e/performance/supervisor/fixture.py --out .runs/performance/local-01 --case timeout
```

The fixture retains a real three-process command tree's attempt, output, owner and
cleanup receipt. `--case ok`, `fail` and `both` exercise success, nonzero exit and
output overflow. Each invocation requires a new output directory. Its host claim
stays retained even after successful process-group cleanup.

## Execution and cancellation

Admission appends and fsyncs a bounded `local_command_reserved` row before launch.
Each trial admits at most eight sequential local commands; pending cleanup blocks
new workload commands, phase advancement and fixture-host release. Explicit
retention commands use a separate finite reserve even after an unknown workload
outcome; their completion cannot clear the original pending ownership record. The parent records a
private request and launches a guardian. The guardian starts a new session leader,
persists its owner record, then checks parent liveness and the deadline before
opening the gate that permits target execution. The leader rechecks the deadline
after gate wait and immediately before dispatch.
Command arguments have a finite encoding bound and an absolute executable path.
No shell or inherited credential environment is used.

The guardian captures stdout and stderr separately, each with an explicit byte
cap (default 1 MiB, maximum 16 MiB). Overflow fails the command and cancels its
group; captured bytes never exceed the cap. The result checks retained sizes and
pipe completion. These are output-capture limits, not filesystem, CPU, memory or
descendant-count containment for the command itself.

The session leader remains unreaped until all group signals finish. This pins the
PID/PGID against reuse during TERM/KILL cancellation. The guardian then reaps it
and independently checks group absence with signal 0; it never sends another
cancelling signal after reap. Target PID/exit status (or unknown exit), leader
PID/exit status, signals sent, output counts and cleanup readback enter the local
receipt. Grandchild exit codes are not observed; the fixture separately checks
every recorded child/grandchild PID is absent.

Parent loss closes a liveness pipe and triggers guardian cancellation. A separate
leader watchdog detects guardian loss and enforces the absolute deadline even if
guardian disk I/O stalls. A broken status pipe also triggers cancellation;
notification failure cannot terminate the watchdog. Workload TTL and phase limits
select the earlier bound;
TERM grace and cleanup/readback have separate finite bounds. The supervisor's
remaining duration is conservatively bridged onto shared POSIX `CLOCK_MONOTONIC`.
This avoids assuming older macOS Python `monotonic_ns` origins are shared between
processes. First failure remains recorded when cancellation produces later errors.

## Trust and recovery boundary

`trusted=True` is mandatory. The command must keep all descendants in the owned
process group. POSIX groups do not contain `setsid`/`setpgid` escape, privileged
work or unrelated remote services. Requests for containment or native cleanup are
refused before execution. The result always says `containment: false` and
`native_cleanup: false`. Native containment belongs to the existing lifecycle
helper and remote ownership/readback protocol.

Private receipts bind a random execution token and host/lease/trial identity.
`read_receipt` performs bounded validation and never signals persisted numeric
PIDs. Missing, mismatched, truncated or ambiguous receipts leave the claim
quarantined. There is no automatic restart/recovery release API. Simultaneous loss
of the guardian and leader cannot be recovered safely through POSIX groups; it
requires an independent ownership/cleanup adapter. A complete local receipt also
does not prove cleanup after an unsupported group escape.

Local cleanup never releases a host. The existing explicit retention, independent
host cleanup and generation-bound archive gate remain necessary. Closing `Trial`
also retains its claim. Local fixture release remains a fixture-only operation;
it cannot substitute for native host cleanup or the unimplemented archive fence.

## Native preparation and retention

[`native.Session`](native.py) binds a validated execution-manifest digest and an
immutable `native.json` plan to the trial before any command. Caller-supplied
pins cover the frozen host-run config, known host key, SSH binary and actual
orchestration sources. A pre-baked kit and pinned local resolver are required.
Host-side resolution is refused before preflight can use the default remote.

The sequence is `setup`, `prepare`, `register`, `egress`, `controller`, `cancel`,
`export`, `close`. Each phase is attempted at most once through the existing local
guardian. Setup, preparation, registration, egress and export reuse
[`oswhost.workflow`](../../../host/oswhost/workflow.py) through `remote_factory`.
There is no detached-shell interception. The reserved controller wrapper uses the
registered nonroot CLI and validates its receipt, but its phase currently refuses
with `NATIVE_BUDGET_READBACK_AND_PHASE_GATES_PENDING`. The controller envelope has
a total TTL; it does not claim an authoritative 600-second work-phase measurement.

[`native_transport`](native_transport.py) bounds SSH input, output, duration and
compressed downloads. A streaming tar preflight checks expanded bytes, members,
paths and file sizes before the existing extractor sees a successful fetch.
`TransferBudget` durably reserves maximum operation costs before every call,
including owner installation, heartbeat and export. Unknown transfers receive no
refund. Workload and retention have separate explicit aggregate byte, member and
command ceilings. These are payload/storage limits, not measured network traffic.
An exhausted or uncertain ledger closes its lane. The outer guardian also bounds
the existing synchronous export verifier's duration; it is not a memory sandbox.

## Linux deadline owner

[`native_worker`](native_worker.py) requires Linux root, pidfds and writable cgroup
v2. The adapter installs one immutable source-hashed worker and a permanent private
host claim, then starts a systemd owner with a maximum runtime and `ExecStopPost`
cleanup. The owner records boot identity, host/lease/trial/run identity, manifest
hash, heartbeat expiry, workload TTL and a separate retention deadline. Workload
admission cannot resume after cancellation, uncertain state persistence or TTL.

Each command has its own cgroup, exact absolute deadline and persisted process
birth/cgroup identity before its launch gate opens. Both the launcher and gated
child recheck the owner. The independent watcher also owns the SSH-launched Python
wrapper. Cancellation uses pidfds and identity-checked cgroup handles, never a
stale numeric PID. A successful direct-child exit requires an empty cgroup;
redirected background descendants fail the command and are drained. Malformed
ownership records cannot authorize a signal or skip independently valid cleanup.

After registration, the worker binds the sealed deployment descriptor, whole
registered gateway-config digest and helper incarnation. The descriptor follows
the product's 256 KiB limit; control and gateway files retain a separate 64 KiB
limit. The controller path rechecks these pins, drops to the descriptor's
coordinator UID/GID and requires the existing capped user slice. A missing slice
refuses execution. VM shutdown remains owned by the existing lifecycle helper;
the adapter requests shutdown and retains fresh product cleanup readback.
No worker receipt authorizes host reuse or destruction.

## Remaining native gates

- Registration still needs the coordinated pre-start hook immediately after
  descriptor sealing and before starting the run target. It must persist ownership
  intent and arm the deadline owner before any service starts, then bind actual
  incarnations. The current post-registration bind cannot clean up every ambiguous
  partial registration. Such outcomes retain the host claim. Registration starts
  services; the later controller issues guest STARTs.
- Native activation needs the reviewed budget adapter, effective registered cap
  readback, actual benchmark recipe/source binding and the required archive and
  performance handoffs. A per-call off-host admission hop is not part of this path.
- The coordinator slice needs explicit activation/readback or a proven persistent
  login-session prerequisite. No fallback outside the capped slice is allowed.
- A9 seven-service stop/drain integration, authoritative controller phase cuts,
  reader execution and A13 generation-bound archive-idle acceptance remain open.
  Local Linux worker tests do not establish these native gates.

The opt-in `PERF_NATIVE_LINUX=1` worker tests require an explicitly owned Linux
cgroup environment. Portable tests exercise contracts and a scripted host's actual
prepare/export code; they do not establish native cleanup or performance. Dated
kernel/systemd executions and source hashes are recorded in
`notes/LOG.md`.
