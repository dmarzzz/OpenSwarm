> **Legacy.** This page describes the retired Python runtime under `src/openswarm/`, kept as the
> compatibility reference and the record of what the Rust runtime had to match. Its commands and paths are
> not the current product's. The current equivalent: [`PRODUCT_ROADMAP.md`](../PRODUCT_ROADMAP.md) and [`ROADMAP.md`](../ROADMAP.md).

> Historical Python release plan, preserved from canonical commit `1046278`.
> Its checkboxes and deployment choices apply to that implementation.
> Current work is tracked in [ROADMAP.md](../ROADMAP.md) and [RUST_MIGRATION.md](../RUST_MIGRATION.md).

# OpenSwarm release plan

OpenSwarm runs independent agents in one live world. For example, fifty agents can
trade in a market while the world advances continuously; every action enters an
ordered log and a fresh engine reconstructs the scores from that log. Each agent
gets a jailed Firecracker guest, with model and world access through one edge.

The target is `v0.1.0-rc.1`, running from a Mac CLI against an existing Linux/KVM
machine, with a no-spend rehearsal on the Mac. This is the workflow selected by
the owner on 2026-10-13. The current package remains a development version until
the gates below pass.

## Research and architecture decisions

- Preserve the lab's deterministic engine and fourteen built-in worlds, including
  exact historical replay fixtures. Source pins and port changes accompany the code.
- Separate the sequencer, replica, edge, provider, runner, recorder and scorer.
  Prefer the existing Python world code for compatibility; measure bottlenecks
  before changing languages. Keep the host trusted computing base small.
- Use standard HTTP and an explicitly versioned MCP implementation. Do not copy
  the predecessor's handwritten HTTP parser or call a similar API compatible
  before testing it against an official client.
- Use Smithers for development targets and resumable checks. It does not become
  a sandbox dependency. Inspect the current API because indexed legacy JSX docs
  and the current Effect-based packages differ.
- Keep LiteLLM core with Postgres as decided in `note.md`. Pin distributions and
  hashes, inspect the resolved supply chain, and run a mock-provider integration
  before real spending. Research alternatives in a separate measured comparison.
- Treat host metrics, root-init facts over vsock, and append-only logs as evidence.
  Guest stdout is untrusted text. Never derive identity, completion or score from it.
- Keep the existing `~/OpenSwarm` design project intact. This checkout owns the
  implementation; the earlier design remains a referenced input.

## M0: parity and a usable rehearsal

- [x] Port the fourteen trusted worlds with provenance and golden replay parity.
- [x] Add a single-writer sequencer and an independent replica interface.
- [x] Persist configuration, ordered inputs, events, and final state. Reject
      missing, truncated, oversized, out-of-order and mismatching records.
- [x] Ship `openswarm demo`, `replay`, `doctor` and a Python API.
- [x] Run 3 and 50 concurrent scripted agents without model spending; retain
      throughput, latency, runtime identity and replay evidence.
- [x] Build and run the Smithers check targets using a locked toolchain.

The first development checkpoint at `a01e773` passed all five uncached Smithers
targets, 97 tests with 26 historical fixture subtests, the full Python 3.12 suite
on both Mac and Linux, and exact replay for the 3/50-agent Mac and 50-agent Linux
rehearsals. Its retained evidence archive
contains the Smithers receipts, Mac runs, three-VM trusted bootstrap attempts,
and the GitHub billing failure that prevented hosted CI jobs from starting.
It is development evidence, not a release candidate.

## M1: edge, protocols and model accounting

- [x] Bind agent identity to infrastructure, with namespaced box/agent IDs.
      Reject spoofed headers, unknown source addresses and cross-box claims.
- [x] Enforce request, message, action, model, connection and wait bounds.
- [x] Implement MCP world tools and an OpenEnv-compatible observer/client surface;
      test the claimed protocol versions with official clients.
- [x] Integrate pinned LiteLLM core and Postgres, with a virtual key per agent.
      Provider secrets stay in the proxy. Test mock responses and cancellation.
- [x] Reconcile reservation, attempt, response and terminal records. Unknown usage
      is conservatively charged; a disconnect never turns a forwarded call free.

## M2: verified Firecracker lifecycle

The M1 checks cover the single-host edge and native mock proxy. Official MCP and
OpenEnv clients and the pinned ATIF schema exercise the advertised compatibility
surfaces. Real provider behavior and authenticated cross-host identities remain
separate gates below. The Linux three-agent integration reconciled nine mock
requests with zero held reservations and matched its independent recording.

- [ ] Fail-closed doctor: Linux/KVM, current kernel/microcode, cgroup v2, jailer,
      default seccomp, unique uid/gid, host egress and per-tap fences, SMT/KSM policy.
- [x] Build digest-addressed read-only base disks and bounded thin scratch disks.
      Pin kernel, Firecracker, jailer and guest dependencies with checksums.
- [x] Run guest init with uid separation, cgroup quotas, NoNewPrivs, no userns,
      restricted ptrace/dmesg, bounded tools/output, and root-only vsock facts.
- [x] Execute confinement probes as the agent uid and read back actual limits
      before the world opens. Missing or failed probes prevent start.
- [x] Implement warm snapshots, restore and fork with VMGenID reseeding and
      identity assigned after restore. Measure cold start and restore separately.
- [x] Kill the full guest cohort, prove no survivors, safely collect bounded
      regular files, remove scratch, and verify provider teardown.

## M3: real agents and local workflow

The runtime checks include actual agent-UID confinement and network probes,
adversarial and compatibility fixtures, cold starts, two warm clones, and verified
cleanup. Warm clones received fresh identities, entropy and clocks. These results
do not establish a production-host security audit. A later frozen baseline
completed fifty cold guests with a mock provider, exact replay and cleanup.
Frozen `fdf3eaa` subsequently passed the strict timer matrix, mixed agent/world
journey and fifty-guest run with every identified PIT helper accounted and gone
at teardown. This does not bound all guest-induced host CPU. Scratch
is a bounded guest tmpfs rather than a writable copy of the base image.

- [ ] Implement thin adapters for nanocodex, Codex, Claude Code and pi using pinned
      launch contracts; guest execution only, explicit capabilities per adapter.
- [x] Run wake-on-change episodes with notes retained between episodes and no
      model spending while blocked on world changes. Frozen `44ee20a` passed
      two guests/two episodes, twelve reconciled mock calls and a four-second
      parked interval with no new calls. Controlled wake inputs and limits are
      recorded in [RUNNER.md](RUNNER.md); real-model behavior is separate.
- [x] Run a few real agents through the Mac CLI on Linux/KVM, then the 50-agent
      market parity workload. Distinguish scripted functionality from model behavior.
- [ ] Export versioned trajectories with tested ATIF compatibility; investigate
      token capture as a separate opt-in path with required third-party notices.

## M4: distributed seams and lab integration

- [x] Run sequencer and replica in separate processes on one box.
- [ ] Validate two boxes with authenticated transport, per-game/per-box identity,
      one swarm per box, ordered replication and declared box-loss policy.
- [x] Checkpoint engine state and log offsets; test recovery without duplicate
      accepted actions or silently skipped inputs.
- [ ] Ship the recorder independently, reconcile its shipped log before teardown,
      and integrate the lab's run/evidence contract without importing its hub.
- [x] Run untrusted world bundles in a dedicated guest with bounded vsock messages.

The three/fifty-agent gate uses actual Nanocodex executables with deterministic
mock responses, not a real provider. The fifty-agent baseline `58be238` completed
150 mock calls and exact independent replay. Mixed bundle run
`onebox-54abdcad5e6d` used three agent guests and separate live/replay world guests,
with all five VMMs cleaned up. The later strict run `onebox-8dc66910002c`, at
`fdf3eaa`, completed fifty guests, 150 mock calls, 53 inputs and 321 events with
exact independent replay and all fifty VMM/PIT teardown proofs. Each receipt
validates its own frozen revision.

## M5: release candidate

- [ ] README: purpose, supported platforms, install, first run, security boundary,
      architecture, commands, compatibility table and evidence links.
- [ ] CONTRIBUTING, SECURITY, changelog, third-party notices and troubleshooting.
- [ ] Reproducible wheel/sdist, version consistency, CI on supported Python/OS
      combinations, dependency audit, checksums, provenance and private prerelease.
- [ ] Independent code/security review; fix actionable findings and rerun affected
      journeys. Verify the installed distribution outside the source checkout.
- [ ] Record p50/p95 cold start, restore, action latency, throughput, idle/working
      RSS and CPU at 3/50 agents. Compare to predecessor with equivalent conditions;
      no universal speed claims from synthetic throughput alone.
- [ ] Reconcile every P1 through P14 and S1 through S18 control in `note.md` against real evidence.
      A mocked provider test cannot satisfy this gate.

The [security control reconciliation](../SECURITY_GATES.md) now records every row,
including bounded native successes and explicit gaps. This checkbox remains open
until the partial/blocked controls are resolved or the owner explicitly revises
the intended scope. The identified PIT helper now shares its VMM's verified CPU
quota on the tested profile. Physical-host mitigations and attribution of all
other guest-induced host work remain unproven.

## Wrap-up and next work

Work stopped at the owner's request on 2026-10-13. This is a development
checkpoint, not `v0.1.0-rc.1`. The
third evidence archive
retains frozen `fdf3eaa` gates, native successes, the failed Codex attempt and
confirmed cloud teardown. Final local source checks passed 974 tests with 30
skips; Ruff and package build checks passed. The native
evidence applies to its recorded revisions, not every later source change.
The ordered remaining work is:

1. Complete the two-box lifecycle: compose the existing authenticated contract
   and bridge with capacity admission, actual guest admission, a durable startup
   barrier, box-loss/reconnect handling and independent recorder delivery. The
   unfinished barrier is preserved in
   a draft patch,
   outside the active runtime. Recording transfer and bounded replay have local
   tests; their Linux resource-limit cases and live authenticated shipping still
   need execution. See [RECORDING_TRANSFER.md](RECORDING_TRANSFER.md).
2. Complete native Codex/pi adapter validation and the Claude Code adapter, then
   run a small real-provider smoke test with an explicit provider and spend cap.
   Current successful native agent runs use Nanocodex with a local mock. The final
   Codex attempt hit HTTP 429, exited unsuccessfully and failed accounting
   reconciliation with zero held reservations; pi was skipped. This is retained
   as a failure, not adapter completion.
3. Close production-host admission, controller crash/reboot recovery, stale-jail
   collection, warm fifty-agent admission and the remaining resource/misbehavior
   controls in [SECURITY_GATES.md](../SECURITY_GATES.md). Rerun the isolated
   keepalive/conntrack diagnostic; its setup failures establish no root cause.
4. Finish trajectory export/token-capture scope and lab integration, then compare
   cold/warm performance against the predecessor under equivalent conditions.
5. Complete release documentation, supply-chain audit, reproducible packages,
   supported OS/Python CI, independent review and a final control reconciliation.
   GitHub Actions did not start because of account billing/spending limits.
   Publish the private release candidate only after its gates are satisfied.

## Optimization after the candidate

the lab is the first integration consumer and the optimization
harness. After baseline correctness and isolation are proven, declare bounded
experiments for restore time, memory density, batched wakes and proxy overhead.
Keep security and replay tests as fixed constraints. Follow the lab's experiment
design process before paid experiments. The user's invitation permits this phase;
it does not turn unmeasured changes into a performance result.

## Evidence rules

Each gate needs a command, source revision, environment and retained result.
Distinguish unit tests, local rehearsal, real guest probes and real model runs.
An interrupted attempt is incomplete. A missing terminal record, usage record,
recorder acknowledgement or teardown proof fails the corresponding gate.
