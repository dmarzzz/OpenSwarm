# Agent guest diagnostics

This operator fixture launches one, three or fifty real agent guests through the reviewed
root lifecycle helper and its typed admission registration. It is diagnostic only:
the peer-authenticated edge stub has no world reducer, Witness, ledger, model,
provider key or scoring authority. Passing does not establish full world E2E or
production acceptance.

Build `openswarm-lifecycle-helper` and the `native_diagnostic` example from the
frozen source as the worker's build user. Root runs `run.py prepare` with the
architecture fixture's typed envelope and exact executable/stub paths. Preparation
copies sealed executables, checks the typed Config/public digests and launches
nothing. The run directory is unique and never reused; the generator supports
fresh bounded suffixes after failed attempts.

`run.py execute` requires a separate root-sealed approval JSON binding the exact
config digest, image SHA-256, reviewed helper commit, reviewed guest commit and
both affirmative review gates. It also requires Docker to be stopped and verifies
all registered artifact hashes before launch. The root operator creates this
approval only after the coordinator supplies the actual approval/image receipts.
The `ready_for_start=false` generator flag is informational; it never supplies
permission to execute.

The fixed fixture UIDs are coordinator2001 and edge2002. Root creates separate
trusted helper and service-owned edge directories. The three diagnostic service
cgroups enforce the charged coordinator/edge/helper CPU, memory, PID and NOFILE
limits under a distinct `openswarm-diagnostic-<run>` namespace. Other production
services remain unstarted; their reservations are not claimed as enforcement
proof. The guest cgroups, private UIDs, namespace resources and cleanup belong to
the actual lifecycle helper.

The client durably records every request before START, checks DESCRIBE correlation,
retains paginated root facts, requires matching launch provenance, successful
probes, one scripted episode with exit0 and empty guest cgroup, and Survivors0.
It always attempts emergency STOP after a START outcome. The root harness stops
and joins all services, verifies typed immutable startup/terminal receipts and
both receipt copies, checks three actions per guest at the edge stub, and reads
back absence of owned VMM/PIT/UID/cgroup/jail/namespace/socket resources. Original
logs, journals and failure receipts remain intact. No UID sweep or arbitrary PID
kill is used; only directly owned service processes receive signals.

The fifty-agent diagnostic uses a root-controlled release barrier. Guest views
contain no move before release, and wait calls have a bounded ten-second wait.
The coordinator serializes STARTs and limits STOPs to four. The helper has a
registered and kernel-enforced two-CPU budget, including the additional1.5CPU
in the fresh admission total. It polls idle facts at500ms, keeps its64MiB journal cap and uses a600s
diagnostic deadline; production lifecycle request limits remain unchanged. The
registered episode cap is600s; the outer deadline still bounds the entire cohort.

Before publishing release, the root fixture verifies all50 typed startup/Ready
receipt chains, pins50 actual VMM pidfds and independently reads their UID/GID,
capability/filter, thread, root/namespace and exact VMM/PIT cgroup identities and
limits. All50 pidfds must be live together, including after the immutable
`cohort-live.json` is synced. Only then does root publish a0444 release file with
that proof's digest. Final success additionally requires150 server-counted actions,
50 clean episodes/Survivors0/STOP receipts and no owned resource survivors. This
is functional cohort evidence, not a performance benchmark or world acceptance.

A separate `prepare --fault-one` diagnostic is fixed to three guests, serial
STARTs,120s episodes and a charged/enforced two-CPU helper (total9CPU). It uses
that same live barrier and immutable evidence, then selects registered agent-1
from the typed recipe map, records fault intent durably, and sends SIGKILL only
through its already pinned VMM pidfd. It confirms that pidfd exited while the
other two remain alive before releasing their work. No PID lookup is used to
signal a process. The two healthy guests must each complete three actions and
all normal episode/facts checks. The victim must retain failed or missing facts
with EvidenceIncomplete; no Survivors claim is made for it. `verify-fault` still
requires complete host teardown and immutable startup/Ready evidence. Exactly
one failed client journey, the expected action vector `[0,3,3]`, joined services,
and zero owned host survivors are required for the fault-cleanup result. This
is an expected failure diagnostic, never a normal guest acceptance result.
