# OpenSwarm remaining roadmap

**Active shipping order:** [Product roadmap](PRODUCT_ROADMAP.md), authorized on
2026-10-14 after the product audit. It prioritizes trustworthy UX and recovery,
removes token-cost calculation at the owner's direction, and targets one Docker
Prototype path across Mac/Linux plus Firecracker Isolated mode. The acceptance
gates below remain binding; their historical results retain their original pins.

OpenSwarm's Rust runtime has passed the cold 50-agent development campaign.
The remaining work is to admit warm execution, complete the advertised client and
world contracts, and establish release and production evidence. For example, a
warm run must restore fifty independent agent guests, verify fresh identity and
confinement, and replay every accepted action in a separate world guest.

This backlog is current as of 2026-10-13 Pacific, based on published checkpoint
`1046278` and runtime `a7d6824`. The approved [Rust migration](RUST_MIGRATION.md)
defines M0 through M8 and their acceptance requirements. The work packages below organize
the unfinished requirements without waiving them. An open checkbox means
acceptance is incomplete, even when code already exists. First inventory the
existing receipts against the candidate before scheduling implementation or tests.
The handoff records source pins, evidence and operating context.
The [legacy roadmap](legacy/ROADMAP_LEGACY.md) preserves the earlier Python plan.

## Completed development checkpoint

The campaign archive
and work log support these completed slices:

- [x] Adopt Claude's Rust foundation and README as the canonical product, with
      immutable import provenance, reviewed security changes, Reth-derived
      conventions and Smithers targets.
- [x] Run the cold three-agent CLI journey with live and replay world guests:
      three clean agent episodes and nine accepted actions.
- [x] Run fifty cold agent guests: 100 clean episodes, 300 accepted actions,
      exact independent replay, a bound Witness verdict and reconciled accounting.
      Verify all 52 guest STOPs and independent guest/service cleanup.
- [x] Run pinned Nanocodex inside a guest: two clean episodes, two actions and six
      mock-provider calls, with replay and cleanup.
- [x] Preserve successful and failed attempts, file the evidence archive, and
      destroy the campaign's cloud worker, firewall and temporary keys.

All migration milestones still have acceptance work outstanding. The worker was
admitted with `security_acceptance: false`; no real model-provider calls were
made. Hosted CI was excluded from this campaign at the owner's direction.

## R1: completion behavior and diagnostics (M1, M4, M6)

The next small changes should settle follow-ups found during cold integration.

- [ ] Review and port the preserved bounded world-refusal patch.
      Keep the typed failure and bounded sanitized reason; make the close-response
      fixture match the server response.
- [ ] Define closed-world reads. Post-seal views must use explicitly cached data
      or return a stable closed result without another world call or second
      Witness seal. Test an agent polling through closure.
- [ ] Review the Witness Ready barrier against terminal lifecycle state. Its
      retained terminal flags do not project the last lifecycle State; add the
      required projection or document and prove the existing invariant.
- [ ] Exercise already-fatal finalization: retain the original failure, publish
      no score, and prove emergency cleanup when normal seal/EOF cannot run.

Acceptance requires focused success/failure tests, independent review for changes
to trust boundaries, and a new cold mixed-world journey for changed behavior.
Receipts for `a7d6824` do not certify a different runtime revision.

## R2: worlds, replay and accounting failures (M1, M2, M4)

The combined source has fourteen lab world ports, sixteen Rust parity checks and
151 SDK tests against the pinned lab reference. Native all-world acceptance remains.

- [ ] Exercise every supported world through the canonical registry and dedicated
      live/replay guests. Preserve historical event/final-state bytes; keep
      commons and echo goldens distinct from the fourteen lab fixtures.
- [ ] Complete the recording fault matrix: malformed or unsupported formats,
      gaps/duplicates, mutated events, unsafe file substitutions, record-supplied
      commands, and write/fsync/publication failures. Refuse without host execution
      or an accepted action whose durable record is uncertain.
- [ ] Complete gateway kill/restart and lost-reply cases at reservation, dispatch,
      response and settlement. Forwarded calls retain a conservative charge;
      successful completion requires zero held reservations.
- [ ] Run hostile, stalled, oversized and nondeterministic world cases and failed
      Witness acknowledgments. Require score refusal and independent teardown.

Acceptance is the full M1/M2/M4 matrix on its recorded revision, including negative
cases. Contracts live in [recording](RUST_RECORDING.md),
[accounting](RUST_ACCOUNTING.md) and [world guests](RUST_WORLD_GUESTS.md).

## R3: warm snapshots and ownership-safe recovery (M3, M5)

Warm code is already on canonical main, including trial commit `6ede19b`. Warm
acceptance is outstanding, and the cold Witness rejects snapshot facts. Keep warm
disabled by default until the complete path passes.

- [ ] Reconcile code with [the snapshot contract](RUST_SNAPSHOTS.md) and
      historical integration notes. Complete versioned
      receipt/Witness handling of template/restore/bind facts. Do not reapply
      already merged controller patches. Replace the deliberately unimplemented
      native snapshot test with an actual acceptance journey.
- [ ] Build fresh pinned images/templates. Prove no agent state or secrets enter
      a reusable template; verify VMGenID, fresh entropy, clock, identity, launch
      manifest and confinement on at least two simultaneous restored clones.
- [ ] Charge template storage, per-clone files, all hard limits and host headroom.
      Test bounded pool admission, failed restores and template retirement.
- [ ] Interrupt helper, controller and VMM at every lifecycle phase; recover only
      resources identified by durable ownership records. Test PID reuse, stale or
      malformed claims, foreign resources, reboot and interrupted recovery.
- [ ] Run fifty restored agents plus live/replay world guests, at least two
      episodes each, retained notes and a parked interval with zero model calls.
      Require complete Witness/replay/accounting and independent cleanup.

Acceptance includes every interruption row in the snapshot contract and the M7
warm workload. A restored guest starting successfully is insufficient.

## R4: production host and resource admission (M3, M5)

Production admission needs evidence from the actual candidate host. The deleted
development worker's mitigation profile cannot supply it.

- [ ] Verify physical CPU/topology, kernel/microcode, mitigation, SMT/KSM policy,
      cgroup v2, namespaces, jailer/seccomp, service identities and default-deny
      egress on a host satisfying the declared production policy.
- [ ] Run CPU, memory, PID, FD, disk, device and output saturation cases. Include
      concurrent starts, runner death, blocked control, double-fork/setsid,
      unauthorized vsock/facts access and attempts to signal/trace the runner.
- [ ] Verify PIT-helper attribution, lock acquisition/boot behavior and teardown
      without moving unrelated tasks. State remaining limits on attribution of
      other guest-induced host work.
- [ ] Guest lifetime: replace the very generous 24 h guest lifetime defaults (the world guest's wall and
      CPU-seconds cap, the agents' per-episode timeout; 2026-10-14, after a 900 s boot-anchored default killed a
      50-agent world mid-game) with a host-liveness dead-man switch. The world guest's PID1 tears down cleanly with
      a fact naming "host silent N s" when no host traffic or heartbeat arrives for a bounded interval (30-60 s),
      and the host heartbeats during quiet periods. Hung calls stay bounded by the 5 s WORLDSTEP deadline, CPU by
      the cgroup quota and the game by the host's close. Tests: a world that runs past 900 s survives; a silent host
      tears it down within the interval.
- [ ] Reconcile P1 through P14 and S1 through S18 against Rust evidence and its no-NIC architecture.
      [SECURITY_GATES.md](SECURITY_GATES.md) contains historical Python/TAP evidence;
      its demonstrated rows do not automatically admit Rust.

Acceptance requires fail-closed admission and independent readback on success
and failure. Follow [admission](RUST_ADMISSION.md), [lifecycle](RUST_LIFECYCLE.md)
and [guest enforcement](RUST_GUEST.md).

## R5: installed workflow and public contracts (M0, M6)

The installed product needs a source-pinned matrix for every advertised capability.

- [x] Separate reusable native artifacts from per-run state with
      [native kits](NATIVE_KITS.md): pack, hash verification, spec forks and fresh
      registration preparation. Local CLI contract tests cover reuse and refusals.
- [ ] Compose kit transfer, arbitrary-cohort admission, worker lease, registration,
      provider egress, run, viewer hookup, evidence export and verified teardown
      into the cloud workflow. Accept it on a fresh worker with real-provider
      accounting; local kit tests do not establish native acceptance.
      The [host workflow](DEPLOY.md) (`src/host/openswarm-host build-kit|setup|run|export|close`)
      composes these steps for any Linux/KVM host reachable over SSH; host creation, lease
      and teardown stay outside OpenSwarm. Offline tests and an aarch64 pack/verify of a
      rendered registration exist; no fresh host or real kit build has used it, and the
      planner admits only 1, 3 or 50 agents.
- [ ] Reconcile native spec projection: define the relationship between
      `sandbox.start_parallel` and the helper profile, and enforce the spec's
      `gateway.max_output_tokens` in the generated native gateway configuration.
- [ ] Reconcile combined Smithers checks and skipped/ignored native prerequisites
      against one candidate. Verify installation outside both source checkouts
      and explicit historical recording dispatch.
- [ ] Exercise Mac-to-Linux control with strict host-key checking and a non-root
      controller identity: doctor, run, status, cancel, disconnect/reconnect and
      crash recovery.
- [ ] Run actual pinned Codex, Claude Code and pi adapters separately. Preserve
      visible nonzero exits, zero-action failures, bounded stderr and accounting.
      The passed Nanocodex mock journey does not validate the other clients.
- [ ] Test advertised MCP/OpenEnv/ATIF versions with official clients; complete
      versioned trajectory export and explicitly decide opt-in token capture.
- [ ] Wire and test checkpoint/replica recovery without duplicate accepted actions
      or skipped inputs. Reconcile the implemented recovery crate with its
      [contract](RUST_RECOVERY.md) and native service integration.
- [ ] Complete Apple's three/eight-agent development-profile real-VM journeys with
      its stated platform limits and cleanup. Keep profile acceptance separate.
- [ ] Run a small real-provider smoke only with explicit authorization, a named
      provider, bounded agents/episodes, rate limits and output-token limits.
      Infrastructure authorization is separate from real-provider execution.

Acceptance requires the installed CLI and each capability's own evidence. Keep
unsupported clients/profiles explicit in the compatibility table.

## R6: complete campaign and measured performance (M7)

The final campaign freezes source, binaries, lockfiles, images, host policy,
workload counts and resource limits before execution.

- [ ] Repeat cold and warm 3/50-agent runs with separate live/replay worlds on
      admitted capacity, using actual pinned clients with deterministic mocks.
      The archived 50-agent workload used scripted agents; the separate actual
      Nanocodex journey used one agent.
- [ ] Execute remaining M7 faults: spoofing, corrupted records, lost provider
      replies, ledger/Witness write failure, stalls, process/VM death, controller
      interruption and reconnect. Record expected refusal separately from success.
- [ ] Measure boot, probes/admission, restore, action/wake/gateway latency,
      throughput, aggregate cgroup CPU/memory and teardown separately; report
      p50/p95/p99 and sample counts. Freeze regression budgets before optimization.
- [ ] Compare implementations only with equivalent workloads, durability and
      limits. The archived 462.387-second command includes serial startup and
      deliberate waits and establishes no comparative speed claim.
- [ ] Obtain independent evidence review and file a new immutable campaign
      artifact with failed attempts, replay, zero held funds, root facts, all
      STOP readbacks and fresh resource-absence observations.

Hosted CI remains outside the current E2E shipping gate. Local checks, Smithers
builds and real native execution still need valid receipts for the candidate.

## R7: release and lab integration

Release preparation follows acceptance of the product's declared scope.

- [ ] Reconcile README, compatibility, contribution/security docs, changelog,
      troubleshooting and third-party notices against proven capabilities.
- [ ] Build reproducible Rust binaries and SDK wheel/sdist, validate installation,
      pin/audit dependencies, and publish checksums and provenance. Resolve the
      supported-platform automation policy before a release claim.
- [ ] Finish the lab run/evidence contract without importing its hub. Complete
      independent code/security review and every outstanding control disposition.
- [ ] Publish a private release candidate only after its gates pass. Retire
      redundant Python orchestration in a separate reversible change while
      preserving worlds, fixtures, historical readers and original `note.md`.

OpenSwarm is open source under the MIT licence. Current
version `0.1.0-dev.0` remains a development version.

## R8: distributed extension (M8, after single-host acceptance)

Distributed execution needs its own two-host lifecycle; it does not block the
completed cold single-host checkpoint.

- [ ] Implement authenticated per-game/per-box mTLS identity, capacity/guest
      admission and a durable startup barrier using existing contracts.
- [ ] Test ordered replication, durable prepare/open/finalize, stalled health,
      wrong certificate/scope, box loss and reconnect on two admitted hosts.
- [ ] Stop model admission and guests according to the failure policy; never
      retry uncertain actions automatically or change order on promotion.
- [ ] Deliver recording to the independent Witness and require acknowledgment
      before teardown. Repeat the large campaign across hosts before advertising it.

The unfinished barrier patch
is design context, not admitted runtime code. Start from current Rust contracts
and the [historical bridge](legacy/DISTRIBUTED_BRIDGE.md).

## R10: Live API (openswarm.events/1)

Shipped on 2026-10-14 (branch `claude/live-producers`): the dev-path producer changes P1-P5, P7, P8 and G1, the
`openswarm-collector` and `openswarm-provider` crates, and a live demo (a real 5-agent run followed by the collector,
served by the provider, shown in the viewer, checked by the viewer's conformance oracle). The spec is
[LIVE_API.md](specs/LIVE_API.md). What remains, in order:

- [ ] Native: N1 (receipts gain `at_ms`, `public/lifecycle.jsonl`), N2 (`public/plan.json`), N3 (`public/`
      world events, acts, stats), N4 (`public/calls.jsonl` after replies), N5 (the `openswarm-collector` and
      `openswarm-provider` roles reading `public/` and the built log only), plus the two units in registration.
      Accept on a real native run with the oracle pointed at the provider.
- [ ] Conformance in CI: run the oracle (`~/openswarm-viewer/src/viewer/tests/live/test_conformance.py --url`) against the Rust
      provider on the checked-in fixtures; keep the oracle's goldens and the collector's goldens equal.
- [ ] Reducer parity: one normative reducer. Reconcile in-flight calls closed by call id,
      `mixed` client/model and host vs guest ready ms with the oracle, then regenerate
      the reference snapshot. Monetary sums were removed by S0 and must not return.
- [x] Provider lag metric measured from the record's write time, not the event's `t` (spec §3.1): shipped 2026-10-14
      with the collector's `live/metrics.jsonl` and `appendedAt` (spec §9.1); collector hold 25 ms / poll 20 ms the same
      day, lag p50 127 → 38 ms (`src/reports/live-api-perf-2026-10-14/`).
- [ ] Episode facts: fold the P4 `episode` fact's exit code and memory figures into `agent.episode ended`
      instead of dropping them.
- [ ] Bundle on native from `public/` projections; the digest over the manifest's file table once the seal
      skips collector-owned files everywhere.
- [ ] Review nits carried over: `bundle_locks` never pruned; a stale `.p<pid>` socket dir blocks a bind; the
      runner is added to its cgroup leaf after fork (add before exec); the runner's `Cancel` control timeout is
      shorter than init's cancel path; `Tail` should refuse a record shorter than its saved offset; scrub patterns
      for `Bearer`, `[::1]:port`, Windows paths.
- [ ] Tamper evidence: R9 / issue #3 (hash-chained Witness log with anchored checkpoints) builds on the
      collector's built log.
- [ ] The Apple real-VM journey as a routine check: the five dormant apple-path bugs this work fixed (guest-image
      target, legacy facts header, guest limits, read-only sysctl, cgroup EBUSY) would have stayed hidden without
      one.

## Shipping each slice

Each contributor takes one bounded behavior from current main with an exact base
and disjoint file ownership or a separate worktree. Use Smithers, run focused
failure cases, obtain independent review for changes to trust boundaries, update
the import adaptations and gate ledger, and publish tested commits directly to
main. Preserve original failures and source-bound receipts. The
handoff contains build and collaboration entry points.
