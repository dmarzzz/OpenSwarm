> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [Run a kit on a Linux/KVM host](../DEPLOY.md) and `openswarm run --on`.

# Controlling a Linux worker from a Mac

Install the same OpenSwarm package version on the controller and worker. The
worker needs Linux/KVM for Firecracker; the controller needs Python and OpenSSH.
Provision hosts separately, using the deployment tooling for the current test deployment.
Trust the worker's SSH host key through the normal provisioning process first.

```sh
openswarm doctor --host root@worker.example \
  --identity ~/.ssh/openswarm \
  --python /opt/openswarm/venv/bin/python
```

This runs the installed worker module through authenticated SSH and prints its
observed host checks. The default remote Python path is shown above. `--port`
selects a nonstandard SSH port. SSH aliases work, so a user's existing host
configuration can supply the address and identity. Batch mode refuses password
prompts. Host-key checking is mandatory; the controller never forwards an SSH
agent or opens a network listener.

The control protocol accepts one bounded JSON request on stdin. Unknown fields,
operations and package versions are rejected. Commands use fixed arguments;
neither a shell program nor agent code is accepted in the request. Replies have
a 1 MiB limit, diagnostics a 16 KiB limit, and each exchange has a 30-second
deadline. Floods, failed commands and timeouts never report readiness.

The read-only `doctor` operation has `host-bootstrap-only` scope. It
checks KVM, jailer prerequisites, cgroup availability and host settings. A ready
result does not admit an agent or establish guest confinement.

The SSH account needs the authority required for the check; the privileged
bootstrap doctor currently requires root. This control connection is for the
operator. Guests cannot access it and receive no SSH credential.

Real validation used the Mac CLI against the provisioned x86_64 DigitalOcean
worker. Its observed KVM API version was 12, and every bootstrap check passed.
This establishes the control path and that host's bootstrap prerequisites.

## Confined mock runs

The development `run` command submits actual guest agents to a provisioned worker
with a local mock provider. It accepts `--models mock`; real provider spending is
not yet exposed by this command. The fixed worker profile owns all paths and
credentials. The request contains a random job ID, agent count, duration and an
optional fixed world selector.

```sh
openswarm run --host root@worker.example --identity ~/.ssh/openswarm \
  --python /opt/openswarm/venv/bin/python --agents 3 --seconds 120 \
  --models mock --output .runs/first-confined-run
```

Before sending the request, the controller durably writes `submission.json` with
its reconciliation ID. The worker durably publishes its child PID and process
start identity before releasing a private startup gate. Failure to publish that
record kills the still-gated child before it can acquire resources. The worker
starts a bounded job in a separate session;
closing SSH does not resubmit or discard that job. The controller observes its
status using fresh authenticated SSH exchanges. A lost submission reply has an
unknown outcome: inspect the retained ID instead of starting another run.

```sh
openswarm run-status JOB_ID --host root@worker.example \
  --identity ~/.ssh/openswarm --python /opt/openswarm/venv/bin/python
```

The worker accepts a repeated submission ID only for the identical request and
returns its existing state. It never retries an incomplete job. A process exit
without a persisted terminal receipt is `incomplete`, never success. Only one
one-box run may own the worker lifecycle lock. The API has no arbitrary command,
user-selected secret path, package installation, or cloud provisioning operation.

An operator must install the same package plus its `models` extra on the worker,
provision the fixed service accounts, pinned guest image, native mock proxy and
database, and create a root-owned `/etc/openswarm/worker.json`:

```json
{
  "schema": "openswarm.worker-profile.v1",
  "manifest": "/opt/openswarm/artifacts/runtime-manifest.json",
  "operator": "/opt/openswarm/models/operator.json",
  "output_parent": "/opt/openswarm/sessions",
  "jobs": "/opt/openswarm/jobs"
}
```

Every path component must be root-owned and must reject group/other writes.
The operator file is mode 0600 and remains on the worker. Guest peers receive
only their infrastructure-assigned identity and a public placeholder credential.
The privileged supervisor owns Firecracker lifecycle; world, edge, recorder,
scorer and participant runner execute under distinct unprivileged UIDs with
verified `NoNewPrivs`, groups and capabilities. Each service has a fresh cgroup;
cleanup proves its entire cohort empty even if the leader has already exited.
The runner receives a Unix socket capability for bounded START, POLL, FINISH
and STOP operations on its assigned guests. Kernel peer credentials authenticate
both ends. Root retains collected output and verifies completed episode facts
before accepting the runner's terminal report.

Memory admission reads the actual host headroom and proxy, mock and PostgreSQL
hard limits before creating guests. It budgets each VMM at 768 MiB and reserves
space for bounded host services and operating-system overhead. A successful
small run is not evidence that its worst-case budgets fit: the previous 4 GiB
test worker is refused by the current admission policy.

A terminal success requires guest episode completion, reconciled model charges,
independent recorder acknowledgement and score replay, scratch wiping, guest and
network teardown, and virtual-key revocation. Failed evidence still triggers
cleanup and retains a failed receipt. A failed proof of guest death retains the
host firewall. The Mac receives a bounded receipt and source digests; full raw
guest output and host event records remain in the worker's protected run folder.

The three-agent integration at development commit `63997c7` passed with real
Nanocodex guests and a local mock model: nine requests reconciled, all three
agents submitted accepted orders, independent recording and scoring agreed,
and all guests, TAPs, firewall rules and virtual keys were cleaned up. Earlier
failed attempts remain in the evidence. One exposed a missing grant to the
proxy's private Prisma query-engine socket; the deployment now verifies that
exact live helper before granting its port.

The installed wheel at `837ffed` passed a second three-guest journey with the
unprivileged runner, root broker, service cgroups and strict capacity admission.
The Mac CLI was terminated with SIGTERM while the worker was running; a new SSH
client reconciled that same job to successful completion. All nine mock calls
reconciled, the independent copy replayed exactly on the Mac, and service,
guest, network and key cleanup all passed. Its receipt also retains separate
startup phases and idle/working resource measurements.

The installed `58be238` Mac controller and Linux wheel also completed fifty
Nanocodex guests in `onebox-8a229838047d`: 150 accepted mock calls, 50 accepted
actions, 25 trades and zero held model reservations. All 53 inputs, 320 events
and the full final state matched independent replay on the Mac. Each guest
completed one episode; all fifty VMM/cohort/network cleanup proofs passed,
keys were revoked, and a subsequent host readback found no VMMs or run rules.
This baseline predates strict PIT-helper accounting; that newer provider needs
its own native evidence. The retained run is a single cold-start workload,
not a warm-density or real-provider benchmark.

This remains a development workflow; mock responses establish plumbing and
accounting, not real model behavior. The nested cloud worker's unresolved
physical-host mitigation evidence also prevents a production isolation claim.

## Packaged guest worlds

The controller can package a flat directory of Python sources without importing
them. For example, the repository's `src/examples/guest-market` extends the
pinned market task and uses the same mock-agent scenario:

```sh
openswarm world-pack src/examples/guest-market --name guest-market \
  --entry task:GuestMarket --output guest-market.json
```

The output is canonical JSON with a SHA-256 digest. Creation refuses an existing
output file. The [bundle format and guest boundary](GUEST_WORLDS.md) describe its
source limits. Packaging does not validate the task by executing it.

The operator installs the bundle and a separately built world image on the
worker, then adds both fixed paths to its root-owned profile:

```json
{
  "world_bundle": "/opt/openswarm/worlds/guest-market.json",
  "world_manifest": "/opt/openswarm/world-image/manifest.json"
}
```

These fields extend the profile above; both are required together. The remote
request selects that installed bundle and never supplies a host path or source:

```sh
openswarm run --host root@worker.example --identity ~/.ssh/openswarm \
  --agents 3 --seconds 120 --models mock --world bundle \
  --output .runs/guest-world-run
```

This mode reserves two additional no-NIC guests for live execution and fresh
replay. World, recorder and scorer run under separate host UIDs; all three must
agree on the durable replay acknowledgment. Participant preflights finish before
the world workloads start, and the world opens before agents can request views.
The command limits duration to 780 seconds to leave 120 seconds inside the
guest world's fixed lifetime for replay and teardown. Missing replay, role or
guest cleanup evidence fails the run. The frozen `58be238` installed Mac CLI
passed this combined journey with three agents and two world guests in mixed
attempt 04: nine mock model calls, exact independent replay and complete owned
cleanup. The [guest-world guide](GUEST_WORLDS.md) records the deployment changes,
retained evidence and remaining fault-injection and scale gates.
