# Product shipping roadmap

The product target is **easy swarm experimentation with constrained access,
reliable cleanup, and verifiable results**. A researcher should be able to change
an experiment, run it, understand progress and failures, compare outcomes, and
repeat it without knowing the host internals.

This is the active shipping order, approved for implementation by the owner on
2026-10-14. It follows the product audit
of `89202f6`, incorporates subsequent main changes through `4e98217`, and retains
the acceptance requirements in [ROADMAP.md](ROADMAP.md) and
[RUST_MIGRATION.md](RUST_MIGRATION.md). Historical campaign results do not accept a
new candidate. Each point below can be split into smaller independently useful
commits, each with its own end-to-end regression run.

## Decisions

- **Remove monetary accounting.** This supersedes the
  audit's pricing repair: no token-to-dollar conversion, price tables, estimated
  spend, or financial reservation logic. Keep raw token usage, request outcomes,
  rate limits, durable call records and unknown-outcome handling. Simulation
  currencies and world scores are unrelated. Preserve historical artifacts.
- **Two user modes:** Prototype with Docker on macOS and Linux; Isolated with
  Firecracker on a suitable Linux host. The built-in-world Docker prototype path
  has passed actual Mac and rootless Linux lifecycle/data checks and is the local
  quickstart. It remains prototyping-only; native production acceptance is still
  outstanding. Keep the working Apple provider during transition. Docker never
  substitutes for native security acceptance or silently replaces Firecracker.
- Preserve the pure engine, one authoritative sequencer, infrastructure-bound
  participant identity, host-held provider credentials, isolated custom worlds,
  exact replay and independently checked cleanup.
- Share a resolved experiment plan and lifecycle results across surfaces. Do not
  hide meaningful isolation differences behind a provider label.
- Optimize the complete researcher journey before adding distributed execution
  or more optional infrastructure. Existing Grafana and model-body work must fit
  that journey, including explicit retention/access controls for sensitive bodies.

## Ordered points

### S0 — remove token-cost calculation (owner override of F03)

S0a covers the primary Rust runtime and its reporting tools. S0b migrates the
legacy Python broker and compatibility consumers without weakening their durable
request-completion checks. The bundled LiteLLM runtime is retired: its internal
calculator cannot be disabled through a verified supported setting compatible
with usage logs. The Rust gateway is the working deployment path. Publish and
validate each separately.

Delete gateway pricing and monetary books; remove dollar fields and aggregation
from current reports, status, collector and dashboards. Keep bounded raw-usage
records and safe request recovery. Version incompatible journals and reject old
active state with a clear explanation; never reinterpret old amounts as zero.
Document the legacy `spend.jsonl` filename if retained for path compatibility.

Acceptance: mocked provider calls traverse the real edge and gateway; serialized
records/status/reports contain usage and outcomes without calculated money;
interruption/restart and malformed usage retain failure semantics. Workspace,
SDK and affected CLI checks pass. Existing archived records remain immutable.

### S1 — recover evidence after failed execution (F01)

S1a permits export after a retained failed execute receipt, attempts service stop
and independent cleanup even when execution failed, retains each failure, and
never converts diagnostic export into an accepted experiment. S1b adds resumable,
ownership-checked stop/recover for partial registration, interruption and lost
connections, with a deadline and an explicit unresolved-resource list.

Acceptance: public CLI failure → export → status preserves the first failure and
the archive, performs cleanup/readback, and reports unresolved resources. A real
native fault campaign is required before S1 is fully accepted; scripted SSH only
proves the wrapper contract. Cloud-host destruction remains explicit and separate.

### S2 — tell the truth about evidence (F04)

Use shared typed summaries for passed/skipped/failed probes, workload completion,
replay, model-call accounting and cleanup. No rehearsal can report confinement
checks as passed. Missing required evidence prevents native acceptance.

Acceptance: real rehearsal terminal/report agree on probe counts, exact replay and
cleanup. Native positive and failed-probe tests retain fail-closed behavior.

### S3 — validate the intended experiment before side effects (F02, F09)

First reject invalid names, durations, clients, teams and unsupported settings.
Then introduce declarative typed world parameters, reject unknown keys with
suggestions, show effective settings/defaults, and validate again inside the
guest. Never import an untrusted world into the host to discover its schema.
Build a shared versioned resolved plan; project or explicitly refuse every field
on each supported profile, including output-token limits and lifecycle parallelism.

Acceptance: all audit repros fail before provisioning; the misspelled parameter
cannot launch; every sweep arm validates; native and development conformance
tests prove the same requested settings reach their owners.

### S4 — make response forwarding complete and bounded (F13)

Fix half-close/drain semantics without holding abandoned keepalive slots forever.
Do not infer response completion from whichever direction last copied a chunk.

Acceptance: fixed-length, chunked and SSE response tests cover half-close before
headers, between chunks and after completion, simultaneous writes and deadlines.
Repeat through real Firecracker vsock before marking native transport accepted.

### S5 — restore publication checks and current entry documentation (F05, F06)

Repair import provenance, executable names and Clippy. Keep the whole-workspace
formatter change mechanical and separate. Publish one current starting page,
supported-profile matrix and troubleshooting route. Remove donor installation
instructions and obsolete spending controls from active guides. Reconcile newer
Nix/native evidence with stale handoff text without claiming unfinished gates.

Acceptance: clean-checkout declared checks pass; source quickstarts execute;
installed binaries work outside the checkout; missing prerequisites produce a
specific repair instruction. The gate receipt distinguishes not-run native checks.

### S6 — prove one cross-platform Prototype lifecycle

Implement a bounded Docker lifecycle prototype before exposing a broad quickstart.
Prove immutable container ownership, timeout cleanup, episode isolation,
resource enforcement, no direct network, no host secrets/socket/home mounts, and
isolated live/replay custom worlds. Verify actual limits, rootless requirements
and cgroup/seccomp compatibility rather than trusting launch flags.

The shipped built-in-world slice passes the same small swarm on Mac Docker
Desktop and Linux rootless Docker, with fresh episode processes, verified UID
cohort cleanup, replay and hostile/failure checks. `/work` persists for the same
agent between episodes; filesystem reset and isolated custom-world guests remain
deferred. No privileged-container workaround or writable host cgroup hierarchy
is used. Docker is the default local Prototype route; the broader native and
custom-world acceptance gates remain open.

### S7 — one install, launch and observe experience (F07)

Ship pinned prebuilt images, actionable preflight and one packaged watch/view
entry point. Stream bounded diagnostics; persist running phase and heartbeat.
Show ready/acting/waiting/failed agents, world changes, model activity and raw
tokens, freshness, result validity and cleanup. Support reconnect and portable
export. Authoritative event identity must remain distinct from agent narrative.

Acceptance: a fresh install watches a native run, identifies a stalled client,
reconnects, exports and stops safely. Staleness is visible. Keyboard and screen
reader users can perform critical controls. No personal external checkout is
required. Four of five new users finish a mock run, inspect/replay it and verify
cleanup within 15 minutes on a prepared host; diagnose an injected failure within
two minutes. These are proposed, unachieved usability targets.

### S8 — bound native lifecycle concurrency and cancellation (F08)

Honor admitted startup parallelism. Bound independent starts, fact polling and
stops with per-operation and whole-phase deadlines; reserve cleanup capacity.
Preserve single world ordering and account for every owned task/resource.

Acceptance: largest admitted cohort with slow starts/stalled facts/failed stops
has measured bounded cancellation and cleanup, preserves the first failure and
does not affect foreign resources. Compare under equivalent native conditions.

Status (2026-10-16): met at 100 agents on g-32vcpu-128gb. Concurrent cold starts
(eight at once) since the bind-mount start path; `run --on --faults` injects
slow starts, stalled facts and failed stops in development admissions; stop lanes
are concurrent and bounded per guest and per lane, retry a refused STOP once, and
stay within the helper's reserved emergency connections; the helper's shutdown
retries a failed STOP. Both 100-agent fault campaigns stopped every guest inside
the run, kept the first failure, left a clean host readback and left foreign
resources intact; the round that leaked two guests is recorded with the fix
(`src/e2e/newcomer/results/2026-10-16/s8-faults/`).

### S9 — finish the everyday experiment loop (F10)

Implement [WORLD_UX.md](WORLD_UX.md) in slices: shared-spec play, typed parameters,
catalog/presets, validated sweeps, paired comparisons and repeat. Preserve failed
trials and lineage. Compare score, latency, raw token usage and failures. Explain
the difference between deterministic replay and rerunning a stochastic model.

Acceptance: a new researcher changes a parameter, tests that exact spec, runs two
arms with matched seeds and repeats without manipulating internal digests.
Preserve WORLD_UX's stronger five-minute changed-experiment-to-50-real-agent target
on a prepared host; it remains unachieved until measured with users.

Status (2026-10-14): WORLD_UX slices 1, 2, 6 and 7 are in `openswarm` (`params`,
`check`, `new`/`init`, `play`, `sweep`, `compare`, `repeat`, code mods and `build`;
WORLD_UX.md "Status"). Sweeps validate every arm first and keep seeds matched;
`compare` shows score, actions, refusals, latency, raw token usage and failures, labelled
lab-equivalent or derived from verified record bytes; `repeat` resolves by digest and
its text separates repeat from replay. Measured with play records and process
rehearsals only; the acceptance with a new researcher and real agents is not run.

### S10 — establish candidate security and capacity (F11, R2–R7)

Pin source, binaries, images, specs and host admission. Run native scripted,
mock-client and actual-client campaigns separately at 3/8/50 agents and the
admitted limit. Include world nondeterminism, guest/service death, storage faults,
disconnects and recovery. Keep original failures and independent teardown.
Measure cold/warm start, accepted work, action/wake tails, gateway overhead,
fairness, CPU/RSS/I/O, replay and teardown under explicit regression budgets.

Acceptance: repeatable raw samples and per-run distributions; bounded overload;
all required native security evidence. No fastest/most-secure comparison without
equivalent competitor conditions. Paid experiments follow their own authorized
design; a local mock pass never authorizes or substitutes for them.

### S11 — integrations, external verification and scale (F12, R8–R9)

Add OpenEnv/verifiers adapters around demonstrated semantics. Distribute whole
independent worlds first. Keep execution distributed behind one world authority
until a different ordering protocol has explicit semantics and tests. Implement
externally anchored Witness checkpoints before stronger multi-party guarantees.

Acceptance: adapters retain identity/replay/failure semantics and runnable
examples. External verification states its root/host trust assumptions. Expand
only after the core install-to-result workflow is accepted.

## Shipping ledger

- Roadmap prepared at `4e98217`; no new acceptance claim.
- S0a: published as `2fd1a38`; candidate passed 1,027 Rust tests (23 ignored),
  workspace Clippy, SDK checks, five process journeys (two repaired stale clients),
  and Apple 3-agent Nanocodex/mock E2E: 9 calls, 79 probes, exact replay, no survivors.
  Evidence: `.runs/product-shipping-20261014/s0/`. Journal format 2 is intentionally
  incompatible with active format-1 state. No Linux candidate acceptance claimed.
- S0b: published as `58967f7` (integrated at `bd03d78`) after independent review. Removed legacy monetary logic;
  usage-v2 refuses databases containing historical ledgers. Real PostgreSQL gate:
  182 passed, including HTTP edge-to-ledger journeys and interrupted-state checks.
  Retired bundled LiteLLM image/configuration and native launchers because pinned
  upstream still calculates costs. Three actual CLI refusals and cleanup/reference
  regressions passed (45 tests). Full Python recheck: 1,044 passed / 37 skipped /
  26 subtests; 19 PostgreSQL skips separately covered, 18 platform/upstream gates
  not run. One initial 200ms mTLS setup timeout is retained; isolated bridge and
  unchanged full rerun passed. Ruff passed. Final integration includes Claude's VM
  timing/provider changes: 246 affected Rust tests passed (10 native ignores),
  Clippy, 3 Python performance tests and two fresh process CLI journeys passed.
  Fresh Apple3 Nanocodex/mock E2E: 9 calls, 79 non-skipped probes, exact replay,
  startup subphase checks and independent cleanup passed. Evidence is under
  `.runs/product-shipping-20261014/s0b-bd03d78/`. Active guides no longer advertise
  rejected monetary settings; see `notes/LOG.md` for preserved first attempts.
- S1a: published as `9d8517f` (integrated at `04fff2d`); 36 host tests and the public CLI
  failed-execute → export → status → close journey passed using scripted SSH.
  Fresh runtime regression: all five process E2Es passed, replay matched and
  61 survivor reports totaled zero. Evidence: `.runs/product-shipping-20261014/s1/`.
  Native fault campaign and broader S1b recovery remain open.
- S1b (partial, updated 2026-10-22; `46a6bb6`, `6f46820`, `168d094`, `527a4e6`, `f208a9d`, then the settled run
  record `69dff88`, `ab68c18`, `283182d`): `openswarm-host recover` after a failed prepare/register/egress or a
  missing execute receipt checks ownership (descriptor run id and registered sha256, locally owned controller key)
  and that the controller is not running, then stops the run's units and reads cleanup back under one deadline,
  writing `recovery/recovery.json` with the first failure and an explicit `unresolved` list shown by `status`;
  `run --on` calls it when a refusal leaves no execute receipt. The ownership check and stop run in one host script
  under the controller's start lock. `export` and `salvage` keep earlier archives. `openswarm stop` on a run whose
  process died before execute recovers and settles the project's record (`recovered` or `failed`; `down` records
  `gone-with-host`); see [DEPLOY.md](DEPLOY.md#recovery-before-execute-ended). Scripted SSH (wrapper contract
  only): 256 host tests, 1 prerequisite skip, macOS, 2026-10-21. Native fault campaign, DigitalOcean
  g-16vcpu-64gb, sfo2, mock gateway (2026-10-21 on `f208a9d`; 2026-10-22 on `f20a7a1` and `1687331`):
  - A, through the public CLI: a run killed at register recovered with `unresolved: []` and a clean host
    readback, on 2026-10-21 through `openswarm-host recover` and on 2026-10-22 through `openswarm stop` (record
    `recovered`; a second `stop` exits 0, `already recovered`).
  - B to E, through `openswarm-host` directly: `recover` against a live controller refused `controller-alive`
    and left it running (B); a launch racing `recover` lost the start lock and refused `not started: the run was
    recovered` (C), where the launch was a harness (`launch_only.py`, `workflow.execute` with the nonroot SSH
    pre-check stubbed), since the real `execute` in the first attempt refused `controller-not-isolated` before
    reaching the lock; a resent `execute` polled the existing controller and launched none (D); a second
    registration while another run was live refused typed (`gid ... is held by`) and registered after that run
    closed (E). Case E closes the earlier open item of a second registration on one host.

  Verdict against S1's acceptance: every case run passed, but the campaign is incomplete. Open:
  - two concurrent `openswarm stop` on a native host (not run): on 2026-10-22 the 61-minute lease floor
    (`run_budget_s + 1800`, with 1,800 s of endgame already in the budget) refused a second `run --on` on both
    `--ttl 70m` leases. Fixed 2026-10-22: the lease need counts setup, the kit build when the host builds it,
    starts, the game, the endgame, a 900 s export reserve and one 300 s margin once, and a leased run's
    controller stops 900 s before the TTL ([`lease-short`](reference/refusals.md#lease-short)); a 3-agent, 60 s
    run needs 30 min with the kit on the host, so a second run is admitted while 30 min of a lease remain. Host
    tests only; the concurrent stops still need a native lease;
  - no native case has shown a kept `first_failure` (every `recovery.json` has `first_failure: null`) or a
    non-empty `unresolved` list, and cases B to E did not go through the public CLI;
  - after a recovery a later real `execute` refuses `controller-not-isolated`, which names isolation for what is
    a recovered run;
  - two concurrent `openswarm-host setup` on one host race on the probe observation (`stale-admission`, then
    `config-changed` on a retry);
  - the `ownership.rs` wiring.

  Evidence: `.runs/native-validate-20261021/`, `.runs/live-1022/`, `notes/LOG.md` 2026-10-21 and 2026-10-22.
- S6: the built-in-world Docker prototype lifecycle and standard data API ship
  together for Mac Desktop and rootless Linux; see [the guide](DOCKER_PROTOTYPE.md)
  and campaign evidence.
  Actual mock-model runs, resource/role probes, replay, verified removal and Mac
  Ctrl-C cleanup pass. Arbitrary custom-world guests remain outside this profile
  and are refused; that part of S6 and native security acceptance remain open.
- S3: published at `ed50c5e`, implemented in `ecb4ae7`, with strict Docker checker
  alignment in `e84fb1c`;
  integrated candidate `84a3b34` includes main through `c55463e`. CLI, host, native
  kit/registration and sweeps share bounded validation and effective plans before
  launch side effects. Sixteen built-ins and four catalog bundles have typed
  parameters; new custom launches require API2 manifests and rebuilt kits. See
  [the validation contract](VALIDATION.md) for profile differences and migrations.
  Rust workspace: 1,122 passed / 23 prerequisite ignores; final affected batch:
  288 passed / 3 ignores. SDK: 363 passed, zero skips; installed wheel: 61 shared
  cases; host: 45 passed; legacy: 1,044 passed / 37 prerequisite skips. Clippy,
  pinned formatting, rustdoc, SDK Pyright and relevant Ruff gates pass.
  Five process E2Es passed on `ecb4ae7`. Fresh Docker E2E on `84a3b34`: six model
  calls, six actions across three agents, 79 non-skipped probes, exact replay,
  strict finished-run record/API parity and independently verified container removal.
  The checker has 23 passing behavioral tests. Evidence: `.runs/s3-20261014/`.
  Docker used the pinned pre-S3 guest image with a built-in mock shell fixture;
  current-source native guest/image and Linux/KVM acceptance remain separate.
- S5 (partial, updated 2026-10-22; commits `859ff95` through `813c4cc` and the review fix `a729429`, based on
  `38c4d22`): on a Mac (macOS) 2026-10-21, `gate.py` receipts for `rust-fmt`, `rust-clippy`, `migration-check`
  (import provenance re-recorded) and `docs` passed and verified; `just docs-check` passed; the corrected legacy CI
  rehearsal step passed locally (50 agents, replay matched). Gateway help no longer says budgets; stale handoff
  text is labelled historical with STATUS.md as owner; troubleshooting covers missing Docker and uv. The rest of
  `//:evidence`, an installed-binary quickstart outside the checkout and every native check were not run. Details:
  `notes/LOG.md` 2026-10-21. No remaining S5 item ran since. Hosted CI starts no job: every GitHub Actions job on
  main is refused for the account's billing (run `39703421562` on `59094f1`, 2026-10-22T01:03Z), so the corrected
  legacy step has not run hosted. Verdict: partial; open are the rest of `//:evidence`, an installed-binary
  quickstart outside the checkout (the S7 viewer journey ran an installed binary outside the checkout for `view`
  only), every native check and a hosted CI run.
- S4 (partial, updated 2026-10-21): the local slice landed in `8983fe0`, `2341d21` and `a105b66` (provenance
  `7735e23`, notes `be89c65`); its Unix-socket tests ran on a Mac (macOS), 2026-10-21. The guest forwarder passes
  a client EOF upstream as `shutdown(Write)` and keeps forwarding the reply until the edge ends it, a write to the
  client fails (upstream closed at once) or, once a reply byte has been forwarded, the edge is silent for a 5 s
  drain bound (upstream and client then shut both ways); before a first reply byte only the edge's own deadlines
  apply. The direction heuristic is gone. Unix-socket tests cover fixed-length, chunked and SSE replies with a
  half-close before headers, after headers and mid-body, a stream outlasting the bound, a reply starting after the
  bound, a half-close racing an 8 MiB reply write, full close and half-close after a complete reply, a silent edge,
  a client that stops reading and a client closed mid-reply. Limits: on vsock a keep-alive client that closes after
  a complete reply holds its edge slot for up to 5 s, and a client that closes before any reply byte holds it until
  the edge's own deadlines. Native run, 2026-10-21, main `f208a9d`, DigitalOcean g-16vcpu-64gb, sfo2, 10 real
  nanocodex agents in pixels, 338 s execute: 4,076 edge requests, 22 rate-limit 429s and 0 `connections` refusals
  over 25 mid-game episode ends, so no agent ran out of its 8 edge slots (`.runs/native-validate-20261021/`).
  Verdict: the local test half of the acceptance is met; native transport is not accepted. Open: slot hold time
  through Firecracker vsock is not measured directly (the edge logs requests, not connections), a half-closed
  streamed reply through vsock was not exercised, and the stopped-reader test (a half-closed client that stops
  reading mid-reply) discriminates only on Linux, since a blocked send on macOS is not woken by `shutdown`, and has
  not run there.
- S7 (partial, updated 2026-10-22; `dee3e85`, `8c7616c`, `930eb46`, `5e5cb2e`). `run --on` persists the run phase
  and a heartbeat in its own progress file every 10 s poll (never the run record), and `ps` shows the heartbeat
  age, marks a running run stale past 50 s and reads `stopping` once `stop` asked. Each incremental poll classifies
  agents (starting, acting, waiting, stalled, stopped, failed) from the helper's lifecycle projection, the
  Witness's input log, and the edge's and gateway's request lines, and names up to five stalled and five failed
  agents in the progress line, the progress file and `ps`; stalled is a 120 s heuristic, and a poll still catching
  up on the host's logs claims none. Evidence: 38 offline cases in `src/host/tests/test_progress.py` (207 host
  tests pass); replaying the two 100-agent chaos100 exports of 2026-10-20 as growing files gave zero stalls in 82
  polls, incremental answers equal to full reads, and exactly the two agents whose requests were removed. Native
  run, 2026-10-21, main `f208a9d`, DigitalOcean g-16vcpu-64gb, sfo2, 10 real agents: 57 `ps` samples every 15 s; in
  the 25 running samples the heartbeat age was 0 to 10 s, never stale, with 0 failed polls, 0 stalled and 0 failed;
  no stalled client was injected (`.runs/native-validate-20261021/`). Packaged viewer (2026-10-21, `2f1df23`,
  `5dafd4b`, `9d6d059`): `openswarm` carries a pinned copy of the openswarm-viewer viewer (`src/viewer`, commit
  `a3a55b1`, 30 files, 1.67 MB) and `view` stages and runs it with no other checkout; `OPENSWARM_VIZ` overrides and
  `doctor` names the viewer. Evidence: an installed binary copied outside the checkout with an isolated `HOME`
  served the page, three.js and the tap's JSON routes for a recorded 2-agent run on port 8793 (the run's host was
  destroyed, so the mirror was seeded from its export and the SSH mirror itself was not exercised); the staged copy
  unlinks a planted symbolic link without following it. The viewer's UI is unchanged. The carried viewer gained the
  tap's Host and Origin checks (`2af4fa5`, openswarm-viewer `612068f`) and forwards on another port (`fbb9cf3`,
  openswarm-viewer `5e2fc92`); `view --allow-host` (`626a9d7`, `1687331`) passes them through: through a local
  forward 200 with the flag and 421 without (macOS, 2026-10-22). Verdict: partial. Open: a fresh install watching
  a live native run through the SSH mirror, a stalled client identified on a native host (only offline replays so
  far), reconnect, prebuilt images (no prebuilt release kit exists), staleness in the viewer, keyboard and screen
  reader control, and the usability targets.
- S2 (partial, updated 2026-10-21; probe summaries only). Probe slice (`b5ef285`, `7c32bb1`, `805f6cf`): one
  `ProbeSummary` (passed, skipped, failed) from `probes.jsonl` feeds `report.md` and both `openswarm run` probe
  lines; no skipped probe is reported as passed. Process rehearsal on 2026-10-21 (Mac): terminal and report both `0
  passed, 57 skipped, 0 failed`, replay match; fail-closed preflight e2e: `3 failed`, world never opened; Apple
  8-VM run: `208 passed, 1 skipped`. Evidence: `.runs/s2-20261021/`. Required probe sets (`8cf8e7d`, `549607a`,
  `7b864aa`): `openswarm_proto::probes` holds the required probe names per guest kind (agent 26, world 20), which
  `swarm-init` runs and the host requires: a Firecracker (native controller) or `apple` guest ready with a required
  probe missing, skipped, failed, conflicting or unknown is refused in preflight (the replay world guest before the
  verdict) with a typed `RequiredProbesError`; the probe line adds `M missing` under `apple`. Apple 8-VM run (Mac,
  2026-10-21): `208 passed, 1 skipped, 0 failed, 0 missing`. Evidence: `.runs/s2-required-20261021/`. Native
  summary (`fcfc37a`, `7ed9ac2`, `177855c`): the native controller counts root's probe facts per guest against its
  required set into the same summary, prints the open and final probe lines and writes them to `controller.json` (a
  native export has no `report.md`; see [run-record.md](reference/run-record.md)). DigitalOcean g-16vcpu-64gb,
  sfo2, 2026-10-21, 3 agents, mock gateway: during play `98 passed, 0 skipped, 0 failed, 0 missing`, after the
  export `118 passed, 0 skipped, 0 failed, 0 missing`, replay match, export accepted, clean cleanup readback
  (`.runs/s2-native-20261021/`). The run's outcome was `inert` (0 actions under the mock gateway), so the native
  positive case covers probe counts only. Verdict: partial. Probe counts agree between terminal and report in a
  real rehearsal and the native positive case passes; fail-closed behavior on a failed probe is shown by the
  process preflight e2e and controller unit tests, not on a native host. Open: shared typed summaries for workload
  completion, replay, model-call accounting and cleanup (so terminal and report agreement on replay and cleanup is
  not yet one summary), a typed skip on `Fact::Probe` (skips are still guest-reported text) and a failed-probe
  journey on a native host. Details: `notes/LOG.md` 2026-10-21.
- S8 and S9: see their status lines in the slice sections. S10 and S11: planned; existing
  code/evidence must be inventoried before new work.
