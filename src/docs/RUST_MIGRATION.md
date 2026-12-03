# Rust migration into canonical OpenSwarm

Status: approved by the active Claude builder and an independent Claude reviewer;
implementation is in progress. The approved v4 document SHA-256 is
`ebdd5d37bbe1c92fa0eb8cd1611e090f510a0d4d69855d68eb02571a9e88e93d`.
Exact session identities and approval text are retained in
`migration_approvals.json`. Subsequent status
updates here do not replace that frozen review receipt.

The cold development campaign is complete at runtime `a7d6824`; broader migration
acceptance remains open. Use [ROADMAP.md](ROADMAP.md) for the ordered remaining
work and HANDOFF.md for published evidence and continuation context.

This roadmap makes `dmarzzz/OpenSwarm` the canonical home of the Rust foundation
from `openswarm-prototype`. It then adds the stronger controls from the
existing OpenSwarm implementation in small, tested changes. For example, fifty
agents will keep their episode loops inside fifty guests, while an independent
replayer verifies every ordered action before a score is accepted. A passing
import build is separate from a passing native isolation test.

The owner's direction is donor-first: Claude's project, README and user
experience become the primary development product on canonical `main` in M0.
The legacy Python implementation supplies reference semantics and controls.
This is a source/product cutover early in the migration; secure native admission
and the final acceptance campaign remain mandatory before security/release claims.

## Decision and source pins

The target architecture is a Rust host, no-NIC agent guests communicating through
bounded vsock relays, and an episode loop inside each guest. Root guest init owns
episode cgroups and cleanup. Host services own identity, sequencing, durable
accounting, recording, independent replay and emergency VM teardown. A narrow
privileged helper manages VM lifecycle; it cannot execute arbitrary host commands
or act as every participant. Arbitrary world bundles run in separate live and
replay guests. Pinned built-in worlds have an explicit trusted classification.

This decision supersedes the Python-runtime preference in the
[historical roadmap](legacy/ROADMAP_LEGACY.md).
The native Rust gateway is retained if it proves the accounting contract; the
LiteLLM/Postgres deployment choice can then be retired. The original `note.md`
remains intact as a historical design and control inventory. Memory safety is
useful but does not establish authorization, isolation or correct accounting.

The reviewed sources are canonical OpenSwarm
`ac2bfdd7a765c7004c1413e36548e11df70dff07` and Claude implementation
`146fd68fe3ccb7b07bfd5cb4513556a89a314616`. The Claude runtime is unchanged from
`ab35aae1a80820952b9bae079f70e1fa538d3fab`; the newer commit adds its handoff.
The initial pin is immutable. Claude's subsequently reviewed T12 hostile/benchmark
delta at `534b4011ea8812725d68bef15b02506d6726c935` is recorded separately in
[`claude-t12.json`](imports/claude-t12.json). Later work enters only through
another reviewed, pinned change. Neither donor's
version string or historical receipts certify the combined implementation.

## Import and coexistence contract

Import an allowlisted snapshot beneath `src/rust/`, retaining the donor's
`bin/`, `crates/`, `guest/`, `py/`, `scripts/`, `examples/` and test relationships.
Keep Cargo/SDK lockfiles and necessary configuration with that workspace. Record
the upstream commit, tree, source/destination paths and SHA-256 of every imported
file in `src/docs/imports/claude.json`; retain the donor history with a namespaced
Git ref. Copy no credentials, generated output or uncommitted donor files.

Canonical AGENTS, governance, `note.md`, release settings and artifact history
remain authoritative. Do not activate donor AGENTS/CLAUDE instructions, automation,
release workflows, installer repository defaults or publishing actions unchanged.
Adopt Claude's README, banner, architecture illustration and documentation style
as the front door. Correct source paths, repository URLs, stale component status,
installation commands and unsupported release/security claims to match the
integrated development build. Preserve the donor's explanation and world example.
Retain relevant upstream specifications as attributed reference documents and
reconcile active contracts here. Imported security/status documents must be
corrected or clearly marked non-authoritative in the import slice; an upstream
claim that world programs are sandboxed is not evidence of current isolation.
OpenSwarm is open source under the MIT licence.

The existing `src/openswarm/` runtime and fourteen worlds remain a clearly labelled
legacy compatibility oracle, not the primary product. Both projects claim the Python import
and distribution name `openswarm`, so their environments must be separate. Both
CLIs also use `openswarm`; root development commands and documentation select Rust.
Expose legacy execution under an explicit `openswarm-legacy` command and dedicated
environment, with tests and historical fixtures preserved. Rust commands run from
`src/rust/` with its pinned toolchain. Recording format and
version select an explicit replay implementation; there is no runtime fallback.

Builds, SDK environments and run outputs live outside `src/`: `.build/`, `.venv-rust-sdk/`
and `.runs/rust-migration/`. The check wrapper pins `CARGO_TARGET_DIR`,
`UV_PROJECT_ENVIRONMENT`, `UV_CACHE_DIR`, `RUFF_CACHE_DIR`, pytest's `cache_dir`
and the native/E2E evidence root outside the source tree, and disables bytecode
generation. Add those locations to `.gitignore` and Smithers discovery pruning.
Current Smithers hashes all source files recursively;
putting `target/` or a virtual environment under the imported workspace would
invalidate its own receipts. Give each release revision a distinct target/output
directory and verify the final binary digest. Fix donor `build.rs` Git-directory
assumptions and source-path discovery after nesting. `OPENSWARM_COMMIT` identifies
the full canonical commit; record donor pin and source digest separately. Root CI must explicitly run
Rust, SDK, legacy Python and cross-runtime checks; Python-only green is insufficient.
The legacy wheel/sdist excludes the Rust subtree; the primary build target emits
the Rust binaries plus SDK wheel. M0 resets the imported RC version to an explicit
development version. Import rejects symlinks, including donor `CLAUDE.md`.

## Sandbox profiles

A mandatory native security gate means Linux/x86-64 Firecracker launched through
the M3 lifecycle helper. Only that profile satisfies M3–M5 native admission and
the M7 large campaign. Apple, Docker and process results are reported separately.

Keep `apple` as a supported local development sandbox on macOS 26+, with its own
three- and eight-agent real-VM journeys in M3/M6. M1/M2 and M3's root/runner/agent
identity split apply unchanged. Require all confinement probes, cohort cleanup
and exact replay. Document its actual isolation: one Virtualization.framework
kernel per agent, no NIC, one relayed edge socket, guest root able to write the
root filesystem because Apple container 1.5 cannot combine `--read-only` and
`--publish-socket`, and a relay currently carried through `--ssh`. There is no
claim of a Linux jailer/seccomp equivalent on the Mac host. Pin/test this Apple
transport contract; it never substitutes for Linux native admission.

Docker is an explicitly selected [prototyping profile](DOCKER_PROTOTYPE.md), on
rootless Linux Engine or macOS Docker Desktop. Agents share the host or Desktop
VM kernel. It preserves the normal data API, identity-bound edge, bounded
records, replay and verified container removal, with container-wide resources
and UID cohort episode cleanup. It is for local prototype workloads the operator
accepts on that boundary, never production hostile multi-tenancy. Process
execution remains explicitly unsandboxed trusted rehearsal. Both require a
recorded reason and neither satisfies native security gates.

## Review and shipping loop

Use the installed Claude CLI for two independent roadmap reviews: a fork of the
builder's context and a fork of the comparative review context. Preserve the
original interactive sessions. Each reviewer returns APPROVE or REQUEST_CHANGES,
with concrete blockers, scope and document digest. Address blockers and obtain
approval of the final document before shipping implementation. Approval of the
roadmap is permission to begin work, not certification of unfinished security.

After approval, Claude implements bounded slices as a contributor. Codex owns
integration and verifies the actual diffs and command output. A separate reviewer
checks trust-boundary changes; the author does not self-approve. Contributors use
disjoint files or isolated worktrees, explicit ownership, exact base revisions and
no shared mutable release binary. Codex handles commits and direct publication to
canonical `main`, as required by this repository. No pull request or force push.
Contributors retain the canonical repository's normal hooks and permission guards.
If remote `main` advances, reconcile and rerun affected checks before publication.

Each slice must have a concrete behavior, focused failure tests, the relevant
static/full suites, a source-pinned receipt, and an updated gate ledger. Merge
Rust changes incrementally as a labelled development build with fail-closed
capability gates. Preserve failures and skips. No mandatory native
gate becomes complete through a macOS skip or a fake provider. Roll back with a
revert commit; retain historical recording readers and evidence.

## M0: import and combined checks

M0 imports the Rust workspace and adopts its README and development CLI as the
canonical starting point. Codex owns import/integration and combined Smithers
checks; Claude/Fable contributors own disjoint packaging, README and security
slices, with separate reviewers. The initial manifest is immutable provenance;
later local edits are recorded separately rather than rewriting donor hashes.

Acceptance: Rust formatting, Clippy with warnings denied, workspace tests, SDK
Ruff/format/Pyright/tests, legacy Python suite/Ruff, each runtime's own fixtures
and the frozen donor market parity fixture all execute. Fourteen-world integration
parity is the later M4 gate; commons/echo need their own deterministic goldens.
Track and fix the reported edge-test `own_uid` temporary-name collision
and typos failures if present; a flaky or red baseline cannot be silently waived.
Tests with absent prerequisites report skipped/ignored, never passed through an
early return. The ledger counts them as not run. Mandatory Linux journeys fail
if they execute no workload assertions. Lock resolution with `--locked`/`--frozen`;
run `cargo deny check advisories` against a pinned advisory-database snapshot
whose revision is recorded, alongside licenses/bans/sources. Pin guest/world
base images and client binaries by digest. The gateway refuses provider-key
files with group/world access, wrong ownership, or an unsafe file type/path.
Pin missing SDK check tools and its build backend in the SDK lock/environment.
The installed candidate works outside the checkout with a trusted mock
journey. Three/fifty process rehearsals can check semantics but carry an explicit
unsandboxed label. No sandbox security claim follows from M0. Import checks reject
unexpected files, path escapes and a changed donor snapshot.
The installed smoke must prove installed SDK resolution and noneditable package
paths; a copied binary cannot silently use its compile-time source checkout.

## M1: strict replay and durable recording

M1 closes the known record-controlled host execution and permissive replay paths.
Port contracts from `replay.py`, `worlds/replay.py`, `journal.py`, `recorder.py` and
`bounded_replay.py` into the Rust record/world layers. Resolve executable worlds
through a trusted registry and verified source pins. Recording-supplied `argv`
never executes on the host. Until M4, refuse arbitrary worlds in the secure path.

Validate schema, exact contiguous sequence, monotonic time, known operation kinds,
required fields, duplicate keys, numeric validity, nesting and size bounds. Read
only bounded regular files with no-follow/nonblocking semantics. Require complete
terminal records and exact event/final-state equality. Define durable append
before apply/acknowledgment, including rename-directory durability. Group commit
is allowed only if it preserves the same acknowledgment and recovery contract.
Declare the recording format/version and a format-to-replayer dispatch table in
M1, before later milestones produce records. Unsupported versions refuse; legacy
Python recordings select their preserved reader explicitly. M6 versions public
protocols, not the first recording format.

Acceptance includes wrong sequence `999999`, gaps, duplicates, unknown operations,
backward time, body mutations, missing final/events, truncation, excessive input,
symlink/FIFO/hardlink substitutions and a recording with a marker-writing command.
Every invalid recording must refuse without executing that command. Inject write,
fsync and publication failures: uncertain durability cannot produce an accepted
action or a successful completion receipt. M1 depends on M0.

## M2: durable model accounting

M2 retains the Rust gateway while porting `models/accounting.py`, `policy.py` and
`service.py` invariants: integer currency, reserve-before-dispatch, durable call
states, conservative unknown usage, one terminal settlement and immutable policy
binding. The current donor loses in-flight reservations and rate windows on
restart; those are explicit blockers. Storage failure stops admission. Bounded
queues, request limits and cancellation cannot bypass the ledger.

Acceptance kills/restarts the gateway at each transition: reservation, dispatch,
response and settlement. Test lost replies, concurrent exhaustion, retries,
provider stalls, invalid usage and journal errors. Forwarded calls never become
free after restart, uncertain calls keep a conservative charge, and successful
completion has zero held reservations with complete reconciliation. Provider keys
remain outside guests, argv, logs and artifacts. M2 depends on M0 and uses M1 for
final evidence publication. The storage engine choice is made in a reviewed ADR.

## M3: host authority and guest enforcement

M3 separates world, edge, gateway, witness and VM-helper identities and
cgroups. Resolve the nonroot-CLI/root-provider contradiction through a fixed-verb
helper authenticated by peer credentials, with immutable owned-VM handles,
bounded messages and cancellation-safe emergency stop. Port `runtime_broker.py`
ownership/authentication patterns without its shared runner's broad agent grant.

Keep the Rust guest loop. Root init enforces per-episode cgroup limits, deadline,
kill/reap and empty-cohort proof before a new episode. Port the controls from
`sandbox/runtime_init.c`, probes and emergency smoke paths: final agent seccomp,
UID/capability isolation, restricted userns/ptrace/dmesg and a root-only facts
channel. Host emergency teardown remains independent of guest control replies.
Use three identities inside each guest: root init, a runner UID and an agent UID.
The agent cannot signal, trace or write to the runner. Init launches only pinned
client entrypoints at the runner's request; client tools execute as the agent UID.
Episode facts come from init or the separately authenticated runner through the
trusted facts path, with root-owned cgroup observations for cleanup. No agent-UID
message or stdout is authoritative. Distinguish workload output from root facts.

Acceptance runs real distinct-UID IPC and real guests. Reject unknown callers,
foreign VM handles, bad ownership/ancestors, arbitrary paths/verbs, identity
spoofing and oversized frames. An edge caller cannot access provider keys or
administer the world. Guest probes verify no NIC/nonloopback routes and deny
unauthorized vsock/root-facts access. Exercise double-fork, setsid, memory/output
flood, ignored timeout, runner death and blocked control. Root facts and host
readback must prove cleanup; guest stdout cannot certify it. M3 depends on M0;
secure run admission requires M1 and M2.
Also exercise agent attempts to kill/trace/write the runner or forge episode
facts. Concurrent jail starts and a crash at each UID-claim step cannot assign
one UID to two live jails. Publish complete claims atomically under a lock or
exclusive link protocol; an empty in-progress file is never treated as stale.
Verify actual VMM thread seccomp, effective capabilities and namespace inode/ownership.
The no-NIC profile creates no TAP device.
Early M3 native tests use checksum-pinned donor kernel/image/jailer artifacts;
M5 adds final-profile capacity/recovery and reproducible build admission. A pin
identifies an artifact and does not itself prove the artifact's confinement.

## M4: isolated worlds and compatibility

M4 moves arbitrary world code into dedicated live and fresh replay guests, with
bounded RPC, immutable bundle hashes and an independent witness. Port
`guestworld/`, `sandbox/world*` and the fourteen historical semantics/fixtures.
Preserve Python world definitions through an explicit SDK/compatibility adapter
where practical; a Rust host does not require rewriting every world in Rust.
Pin the world image's Python interpreter and dependencies: Python representation
and printable-character semantics are part of historical byte-exact parity.

Acceptance checks every historical fixture and golden event/final state. A
malicious world cannot read host files, execute host commands, forge root facts
or keep children alive after teardown. Nondeterministic, oversized, stalled or
malformed responses fail. Live/replay guests have distinct identities; missing
witness acknowledgment prevents score acceptance. M4 depends on M1 and M3.

## M5: resource admission, recovery and snapshots

M5 ports pinned image/VMM/jailer manifests, default-deny host service egress,
CPU/memory/PID/FD/disk/device caps, startup readback, capacity admission and
independent orphan recovery. Preserve no-NIC guests; do not reintroduce TAP
networking for donor parity. Port the identified x86 PIT-helper quota/readback
and teardown controls. Those controls do not prove all guest-induced host work
is attributed. Production host mitigations remain a separate admission gate.

Then port pristine warm snapshots with fresh post-restore identity, entropy,
clock and VMGenID, a bounded pool, immutable manifests and normal/failed restore
cleanup. Verify at least two clones and repeat final-profile confinement probes.
No agent state or secret may enter a reusable template.

Acceptance saturates CPU, memory, descriptors, output and disk; interrupts
supervisor/worker/VM at each lifecycle phase; and proves only owned resources
are reclaimed. PIT ambiguity refuses without moving unrelated tasks. Independent
readback finds no owned VMM/helper/service cohort, jail, namespace or stale UID
claim after success or failure. Capacity uses hard caps plus service/kernel
headroom rather than summed idle RSS. M5 depends on M3 and mixed-world checks M4.

## M6: public contracts and installed cutover candidate

M6 preserves tested MCP/OpenEnv/ATIF versions where advertised, official client
journeys, checkpoint/replica recovery and wake/notes behavior. Version public
specs. Use the authenticated SSH transport and strict host-key checking from
[CONTROL.md](legacy/CONTROL.md) for the Mac controller to Linux worker path, independent
of M8's later two-box mTLS. Implement
installed-package source resolution. Test Nanocodex first; list Codex, Claude
Code and pi separately until each actual pinned client passes. Client failure,
stderr and retry exhaustion must remain visible and prevent false completion.
Include the pinned Nanocodex `--local run` launch contract, supported model IDs,
`service_tier` handling and a client-nonzero/zero-action case in native tests.
Collect bounded client stderr from the guest without treating it as root facts.

Acceptance includes fresh installation outside both checkouts, doctor, run,
status, cancellation, crash recovery, replay and historical recording dispatch.
Preserve the native gateway's Anthropic Messages route as an explicit capability,
with its own bounded requests, accounting and Claude Code client journey.
The development runtime is ready for secure native acceptance after M1–M5 and
the claimed M6 capabilities pass. M0 already makes Rust the source/product default;
the completed campaign admits its tested native profile for supported use.
No automatic downgrade to processes, Docker or a weaker sandbox is permitted.

## M7: final end-to-end campaign and native acceptance

M7 freezes one canonical commit, lockfiles, installed binaries, kernel, images,
VMM and host profile. Build in revision-specific paths and hash the artifacts on
both Mac and Linux. Retain commands, timings, stdout/stderr, source/environment
digests and pass/fail/skip status for every attempt under `.runs/rust-migration/`.
Publish the final evidence bundle with the release. A reviewer independent of
the implementer checks the receipts before native acceptance is declared.
The first secure campaign targets x86-64 Linux and records CPU model, kernel and
microcode. Other architectures require an independently admitted syscall/resource
profile before they may claim equivalent secure support.

The mandatory development campaign uses actual guest agent executables with a
deterministic mock model, without model-provider spending:

1. Run three real cold agent guests, then three agents plus separate live/replay
   world guests through the installed Mac-to-Linux CLI.
2. Run fifty cold guests, then fifty warm guests. Each healthy agent completes at
   least two episodes and one accepted action per episode. Include a controlled
   parked interval with zero model calls and retained notes. Declare exact call,
   action and episode counts in the workload manifest before execution.
3. Repeat the mixed-world case at fifty agents plus two world guests only if the
   host passes explicit capacity admission for all fifty-two guests. Otherwise
   use a larger admitted host; do not silently reduce this mandatory workload.
4. Run separate fault cases for identity spoofing, hostile agents/worlds,
   corrupted recordings, lost provider replies, ledger/witness write failure,
   guest/control stalls, process/VM death, controller interruption and reconnect.
   Expected refusal plus verified cleanup is a fault-test pass, never a successful
   workload. Failure paths must not publish a score or silently retry uncertain
   actions. Check every cohort and owned host resource independently afterward.
5. Independently replay every successful run and require exact inputs/events/final
   state, complete accounting, zero held reservations, all mandatory confinement
   facts and every teardown receipt. No mandatory Linux test may be skipped.
6. Measure cold boot, admission/probes, warm restore, action/wake/gateway latency,
   throughput, aggregate cgroup CPU/memory and teardown separately. Report p50,
   p95, p99 with sample counts. Freeze numeric regression budgets after the first
   matched baseline and before optimization. Compare implementations only with
   equivalent workload, durability mode/group-commit window and resource limits; omit a comparison if
   those conditions cannot be established. Failed runs never enter speed claims.

The completed cold campaign's development worker, dedicated firewall and task
keys were destroyed; the handoff links the deletion evidence.
No earlier worker mentioned in donor documents is assumed available or admitted.
Further native work needs fresh capacity and host admission. The owner has
authorized a temporary machine sized for this campaign.
Select sufficient capacity, record its current price, set a short lease and verify
teardown; additional infrastructure confirmation is not required. The old Python budget was about 47.75 GiB of hard limits for 52
guests; recompute Rust service/guest limits rather than importing that number.

A small real-provider smoke is a separate, explicitly authorized gate with a named
provider, bounded agents/episodes, rate limits and output-token limits. OpenSwarm
does not calculate token costs. The mock campaign does not prove real-provider
or model behavior. Physical-host mitigation requirements and unresolved accounting of all
guest-induced host CPU must be stated in the final report. A development pass
does not authorize a production-security label or `v0.1.0-rc.1` automatically.

After the mandatory campaign, admit the Rust runtime's tested native profile,
publish the tested commit to `main`, and keep a versioned historical replay path.
Retire redundant Python orchestration in a separate reversible change after the
compatibility contract is preserved. Keep the Python worlds, fixtures and useful
regression tests. The release plan's remaining production gates stay explicit.

## M8: distributed extension after the single-host campaign

M8 completes two-box mTLS identity, startup barrier, ordered replication, box-loss
policy, uncertain-action handling and independently shipped recording. Port the
tested contracts/bridge, not the unfinished barrier patch as admitted code.
Neither donor currently proves the full lifecycle. This is a later capability,
not a prerequisite for the fifty-guest single-host native acceptance.

Acceptance requires two real admitted hosts, wrong-certificate/scope refusal,
stalled health, box loss/reconnect and durable prepare/open/finalize behavior.
Both boxes stop model admission and guests on the declared failure; no promotion
changes order and no uncertain write is retried automatically. Independent
witness acknowledgment precedes teardown. Repeat the large campaign
across hosts before advertising distributed support.

## Gate ledger

No migration milestone has complete acceptance yet. The Rust import, primary
README, development version, Reth conventions, Smithers build targets and
reviewed M1–M5 implementation slices are integrated on canonical development
source. Fourteen lab world ports and the transport boundary are integrated:
sixteen Rust parity checks and 151 SDK tests against the pinned lab reference
pass. These results do not establish every native acceptance requirement.

Canonical source a7d6824 has passed the complete cold native CLI journey on the
dedicated Linux/KVM development worker: fifty agents, two episodes each, exactly
300 accepted pings with no refusals, two clean live/replay world episodes, a
matching independently bound Witness verdict, and a sealed reconciled ledger
with zero held reservations. All52 guest STOP readbacks passed; independent
kernel and service observations found no owned resources and all five services
stopped. The smaller three-agent full journey and separate controlled-death
fixture also passed. Independent observers captured51 concurrent Ready VMMs
and checked all153 current threads. Lazy thread additions are recorded explicitly;
the failed original immutable-thread-set observer is retained in the evidence.

These are development-host cold-path results, not completion of every M7 gate.
Warm snapshots remain disabled by default; the cold Witness explicitly refuses
snapshot facts, and full warm acceptance is outstanding. Native parity for all
worlds, production host admission and the other listed migration requirements
remain separate gates. Failed integration runs are retained alongside reviewed
fixes and their cleanup observations. The pinned Nanocodex guest journey is the
last completed test in the current cold campaign: two clean actual client episodes,
two accepted pings, six mock-provider calls, matching replay and complete cleanup.
No paid provider call was made.

At the owner's direction, hosted CI is not a prerequisite for this campaign.
Smithers builds, focused tests, real KVM execution and independent evidence
verification remain the acceptance path. The worker is a development environment;
its host mitigation profile does not establish production security acceptance.
For each completed slice, record its commit, reviewer, exact test commands,
receipt paths, declared skips, remaining limits and next slice in `notes/LOG.md`.
Update this document's review status only from the retained Claude review results.
