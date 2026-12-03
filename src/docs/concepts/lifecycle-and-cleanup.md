# Lifecycle and cleanup

A run has seven phases, and it is a run only when the last one proves the others left nothing behind. `openswarm run`
exits 0 only when the world opened and closed, the replay matched, no process survived in any guest and every
sandbox's teardown was read back. This page walks the phases, says what happens when one fails, and says what to do
when a run is interrupted. The step-by-step account for the development profiles is in
[`RUNNING.md`](../../rust/docs/RUNNING.md#what-run-does); the host workflow's receipts for a native run are in
[`DEPLOY.md`](../DEPLOY.md#the-steps-and-their-receipts).

## The phases

```mermaid
stateDiagram-v2
    [*] --> check
    check --> directories: spec passes every rule
    check --> [*]: refused, one screen ending in the fix
    directories --> services: run dir + private socket dir
    services --> preflight: gateway, world server, edge ready
    preflight --> open: every guest ready, no probe failed
    preflight --> endgame: a sandbox failed, a probe failed, or ready timed out<br/>(world never opened: "preflight failed")
    open --> endgame: time limit, all agents done, or Ctrl-C
    endgame --> record: every guest stopped and read back, services stopped
    record --> [*]: replay.json, manifest.json, report.md
```

| Phase | What happens | What ends it early |
|---|---|---|
| 1. check | the spec parses and passes every rule; every client is one the guest has; model clients have a gateway; the key file is a private regular file; the world resolves | a refusal, one screen ending in the fix; nothing was created |
| 2. directories | `runs/<run id>/` and a private 0700 socket directory holding the sockets and the edge secret | |
| 3. host processes | the gateway, the world server (which starts the world program) and the edge, each in its own process group, each ready when its socket or ready line answers | a service that fails to start |
| 4. preflight | the host's own probe at the gateway's socket; the provider prepares the image once and records its digest; every sandbox starts, at most `start_parallel` at a time; every guest reports facts and probe results; a guest must be ready within `--ready-timeout-s` (180 s) with no probe failed and, under `apple` or `firecracker`, with every probe of its required set passed (a missing, skipped, conflicting or unknown probe refuses it); the terminal and `report.md` count a skipped probe as skipped, never passed ([run record](../reference/run-record.md)) | any sandbox that does not start, any failed probe, any guest ready without its required set, any guest that ends or times out before ready. The world is **never opened**: it is closed with reason `preflight failed`, the endgame runs, the run exits 1 with the probe named in the manifest and the report |
| 5. open and watch | `open` is the first input; agents act; the world closes on `world.duration_s`, or when every agent's runner has reported done, or on Ctrl-C or SIGTERM (`interrupted by the operator`) | a host process that dies stops the run |
| 6. endgame | the guests see the close and their runners end; the orchestrator waits up to `--endgame-timeout-s` (60 s) for every guest's `done` and `survivors` fact, then stops every sandbox and reads back that it is gone, then stops the edge, the gateway and the world server (SIGTERM, then SIGKILL after 15 s) | a guest that does not report is stopped anyway and the manifest says so |
| 7. record | `replay.json`, then `manifest.json` with the sha256 of every other file and each guest's stop proof, then `report.md` | a replay mismatch makes the run a failure |

Stdout gets two lines at the end: the run directory, and a summary such as `ok: 8 agents (8 acted), closed: time
limit, replay match, survivors 0, top agent-8`.

## What a clean end means

Three independent facts, all recorded in `manifest.json`:

- **No survivors.** Inside each guest, root's `swarm-init` kills the whole process tree, scans `/proc` for any live
  process of the agent's uid, kills again until a scan finds none, and reports the count. A process that survived
  containment is a failure, not a warning.
- **The sandbox is gone.** The provider stops the VM or container and reads back from the runtime that it no longer
  exists. The read-back is the proof, not the stop command's exit status.
- **The services stopped.** Each host process ended, and on a run host `cleanup_check.py` finds no service, VMM,
  cgroup, jail or network namespace of the run left.

On a leased host there is a fourth: after the plugin's `down`, OpenSwarm probes the host's address itself and calls
it gone only when port 22 answers at none of three probes 10 seconds apart, or a different host key answers. The
plugin's reply is recorded as its claim; the probe is the evidence.

## Interruptions

- **Ctrl-C during a development run** reaches the orchestrator only (every service is in its own process group). It
  closes the world with `interrupted by the operator` and runs the endgame and the record phases, so an interrupted
  run still ends with stop proofs and a replay of what was played.
- **Ctrl-C or SIGTERM during `run --on`** ends the controller, stops the run's services on the host, runs
  `cleanup_check.py` there, revokes the controller's key and re-probes the host. The lease stays up for the next run
  until `openswarm down` or its TTL.
- **The controller dies** (laptop asleep, network gone) during a host run: the run on the host continues under its
  registration. `openswarm ps` shows the run's state and the lease's time left; `openswarm logs RUN -f` resumes the
  controller log; `openswarm stop RUN` ends it with the same cleanup. OpenSwarm calls the plugin's `status` every
  two minutes while it holds a host and re-pins the firewall to the controller's current address, so a laptop that
  changed networks reconnects.
- **A failed `execute` on a host.** `run --on` collects diagnostics and performs cleanup as part of the failure
  path; with the host workflow directly, `openswarm-host export` after a failed `run` stops the services, reads
  cleanup independently and keeps the archive, the original error and the cleanup result under `export/`. It exits
  2 (`evidence-rejected`): a failed experiment never becomes an accepted result.
- **A failure before `execute` ended** (a partial registration, a failed egress, a `run` process killed before
  `execute` wrote a receipt). `run --on` runs `openswarm-host recover`, then `close`. Recovery checks that the host's
  descriptor and controller key for this run id are this run's and that its controller is not running, then stops
  the run's services and reads cleanup back, all under one deadline. It writes `recovery/recovery.json` with the
  first failure and an explicit `unresolved` list of survivors and steps that timed out or could not be read. The
  cleanup readback is host-wide: another run's resources on the same host are listed, never stopped
  ([`DEPLOY.md`](../DEPLOY.md#recovery-before-execute-ended)).

## Leases and what they cost

A target plugin's host exists from `up` until `down`. `run --on` leases one with a TTL (`--ttl`, 15 minutes to 6
hours, default 3 hours) and keeps it for the next run; `openswarm ps` shows the time left; `openswarm down --on
TARGET` tears it down. The cloud provider bills the machine for as long as it exists, and OpenSwarm computes no price
anywhere: the operator's bill is the provider's. A plugin is responsible for enforcing the TTL even when the
controller's machine is off; the example DigitalOcean plugin has no watcher, so a droplet it created outlives a
switched-off laptop until `down` ([Run on a cloud host](../getting-started/run-on-a-cloud-host.md)).

## Known limits

- A native run host takes one registration at a time: the per-run groups use fixed GIDs, so a second run on the
  same host collides until the first is closed and its groups cleared (product roadmap S1b).
- Recovery after a partial registration or a controller that wrote no terminal receipt is proven against a
  scripted SSH host only (2026-10-21); no native fault campaign has exercised it yet (S1b).
- Cold starts run eight at once on the native profile. Each jail bind-mounts the sealed kernel and drives
  read-only (hashed once per helper) and takes the PIT creation lock only around its spawn and PIT placement:
  24 starts in 5.8 s and 100 agents ready in 1:54 of execute on 2026-10-16, against 252 s for 24 serial
  starts with per-jail copies on 2026-10-15.

## Related

- [The run record](../reference/run-record.md): the files each phase writes.
- [Troubleshooting](../guides/troubleshooting.md): the refusals by their text.
- [`RUNNING.md`](../../rust/docs/RUNNING.md): the development-profile run, step by step.
