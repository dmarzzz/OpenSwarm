# Status

## CooperBench repeated project-team result, 2026-11-15

Five GPT-5.5 project workers passed 28, 38 and 38 of 43 features versus solo
scores of 21, 22 and 26 under the same five-minute coding allowance per worker.
The mean feature gain was 50.72%, with 2.40 times the estimated API cost and
five times aggregate worker resources. This is a repeated result on one fixed
independent-project workload. The closeout
owns run IDs, failure/cost limits, complete grading, cleanup and the preserved
raw backup. It does not establish general coding gains or a communication benefit.


What is built, what is proven, and what is open, with updates through 2026-10-27. "Built" means the code is on main and its
tests pass. "Proven" means a recorded end-to-end run through the real binary on the named profile, with the record
kept; the evidence paths are in `notes/LOG.md` and the ledgers linked below. "Open" means the
product roadmap still lists it. Nothing here is an audit result: OpenSwarm has not been audited, and the migration
gates that would turn the design's controls into accepted evidence are listed in
[`RUST_MIGRATION.md`](RUST_MIGRATION.md#gate-ledger).

The one-line version: the researcher's path (`new`, `params`, `check`, `play`, `run --on`, `compare`) works end to
end from an installed binary on a fresh DigitalOcean host with fifty real agents; the native profile is the security
boundary by design and has cold-path evidence on a development host; warm starts, a release
and an audit are open.

The [CooperBench adapter](COOPERBENCH.md) is built and has recorded coding-agent
calibration on the Apple development profile on a Mac. The ordinary guest, edge,
gateway, message, patch-submission and replay paths are exercised. The
pilot evidence log
owns the 2026-10-27 completed calibration grading, report, portable content,
accounting and cleanup evidence. The 2026-10-27 confirmation design exceeded the
authorized cap at measured mean costs; its tested cheaper low-reasoning
configurations failed qualification. Paid work under that design stopped. The
private record archive
preserves the pilot campaign's accounted runs and preparation evidence with
explicit cache and binary exclusions. That confirmation remains open. The pilot establishes no paper
finding, cooperation advantage or native security acceptance.

A separately authorized 43-worker coding comparison
completed on DigitalOcean sfo2 with grading on a Mac on 2026-11-14. Both native
exports passed replay and acceptance. Independent feature workers produced patches
sooner but fewer jointly correct features than whole-project workers under the
fixed Git merge policy. The linked log owns the complete grades, costs, source
qualifications and verified cleanup. This is one exploratory comparison, not a
general team-size result or a new migration acceptance gate.

The communication analysis,
completed on a Mac on 2026-11-15 from existing CooperBench records, separates
model calls, sends, delivered copies and repeated visible context. The linked
handoff owns the exact measurements, saved report and limits. It establishes no
causal messaging benefit or verified savings from targeted recipients.

The single-host capacity campaign
completed three of three 320-agent runs on a DigitalOcean mem1 64-vCPU/512-GiB
host on 2026-10-24 and 2026-10-25. Each real Firecracker cohort completed 12
episodes, 12 moves and 36 mock model calls per agent, with exact replay and
independent VM/service cleanup. A 350-agent run passed once and failed its first
repeat on incomplete work. Larger attempts exposed the Witness record bound and
startup limits; the hardware maximum remains unmeasured. The result applies to
the pinned runtime, serial STARTs and finite mock workload in the linked log,
not sustained throughput, real-model quotas or a new migration acceptance gate.

The incremental metrics exporter
is published in the deployment tooling. Its CPU/read component gates and fixed 24-pair
native interference gate pass for the pinned runtime. Independent review verified
all 48 arms and cloud cleanup. The linked log owns source pins, uncertainty,
correctness checks and the cold-render tradeoff. Newer OpenSwarm edge and host
changes are outside that native measurement; the combined source passes its local
integration checks. Earlier failed allocations remain excluded from this result.

The exact byte-search optimization
reduces the work of required secret scanning during optional body capture without changing
recording bounds, ordering, cancellation or durability. On 2026-10-22, a fixed eight-pair
confirmation on an owned DigitalOcean sfo2 g-16vcpu-64gb host measured median paired changes
of −29.460% response p50, −22.290% complete sealed/projected recording time and −22.173% CPU
for the synthetic 256 KiB/concurrency-ten capture-on condition. All fixed confirmation gates
passed, including capture-off p95 controls. Full validation and the corrected ten-agent native
integration passed. These component measurements do not establish a live-swarm speedup;
the linked log retains the first native deadline failure and the original control excursions.

The 2026-10-21 body-worker comparison
failed the publication gate: lower primary synthetic response latency came with slower complete
recording. The worker candidate remains off main; the separate byte-search change is described above. No new
live-swarm performance or isolation result is claimed.

The subsequent body-writer attribution
completed with coherent stage counts and a passing primary instrumentation-validity gate.
It identified substantial pending time and material preparation, writes and final sync costs.
The experimental candidate and instrumentation remain off main.

The bounded two-worker comparison
passed its original component gates. The subsequent
current-main repeat
failed complete-recording and small sequential response-latency gates on 2026-10-22.
The optimization remains off main. Aggregate correctness validation passed after the recorded
fixture, documentation and operator corrections; an earlier world-test timing failure remains
unattributed. The finalization diagnostic
supported body-flush dominance, primarily pending work outside actual sync, with material
stage-level profiling perturbation. The optimization and timers remain experimental; bounded
pipeline-depth investigation remains a separate hypothesis. No live-swarm speedup is established.

## By profile

| Profile | Built | Proven | Open |
|---|---|---|---|
| `play` | determinism check under two hash seeds, replay, records for `compare`; your own world in a Docker container (`--host-dev`: a host subprocess) | every catalog world and the sixteen built-ins play; mapnet at 50 agents and 420 s in 2 to 4 s (2026-10-15) | playing a custom world inside a world guest |
| `docker` (prototype) | containers with no network, read-only root, cgroup limits, per-agent socket mount, root-only facts relay; the collector and live API started with the run | mock-model and data-contract journeys on Docker Desktop (macOS) and rootless Engine (Linux), probes, replay, verified container removal, Ctrl-C cleanup (product roadmap S6, 2026-10-14) | custom worlds (refused by design); it is never a security result |
| `apple` (development) | one Virtualization.framework VM per agent, `--network none`, relayed edge socket, published facts socket | 3- and 8-agent real-VM journeys with all probes, exact replay, cohort cleanup (donor T13; S0 Apple 3-agent Nanocodex/mock E2E 2026-10-14) | a jailer or seccomp equivalent on the Mac host; read-only guest root |
| `firecracker` (native) | jailed KVM microVM per agent, vsock edge and facts, world guests for live and replay, root registration with separate service users, the Witness, admission, kits and per-run world drives, the host workflow and `run --on` | cold 50-agent native journey (scripted echo: 100 episodes, 300 actions, exact replay, 52 guest stop readbacks, 2026-10-13); 50 real Nanocodex agents in mapnet on a leased host (3,039 model calls, zero edge refusals, replay match, 2026-10-14); installed-binary newcomer journey 18 of 18 non-timing steps on a fresh droplet (2026-10-15); eight concurrent cold starts with bind-mounted artifacts: 24 real agents started in 5.8 s with no START failure, 100 real agents all acting 2:30 into execute on g-32vcpu-128gb (2026-10-16); S8 fault campaigns at 100 agents (slow starts, stalled facts, failed stops: every guest stopped in the run, first failure kept, clean readback, foreign resources intact, 2026-10-16); S2, S4, S7 and S1b native runs on DigitalOcean g-16vcpu-64gb, sfo2, 2026-10-21 and 2026-10-22: probe counts, drain, heartbeat and recovery fault cases (see the [shipping ledger](PRODUCT_ROADMAP.md#shipping-ledger)) | warm snapshots; concurrent `stop` on a native host and the other S1b items (the lease need no longer double-counts the endgame, host tests on a Mac 2026-10-22; not yet run on a native host); vsock slot hold time (S4); production host admission; the remaining migration gates M3 to M7 |

## By area

| Area | Status | Evidence | Open |
|---|---|---|---|
| Spec, typed knobs, `check`, `plan` | built | refusal, conformance and kit projection tests; one-screen refusals (S3, WORLD_UX slices 1 and 2) | |
| Engine | built | fourteen lab fixtures replay byte for byte; sixteen parity checks | native parity for every world under the migration's M4 |
| World SDK and the sixteen built-ins | built | 363 SDK tests against the pinned lab reference | |
| Catalog: mapnet, allocator, spinup, pixels ported; recall and market specs | built | exact replay of real lab runs for the ported families | seven families whose lab bundles could not be read (coal-swarm, lunch-rush, ceo-allocator, escrow, tsp-portfolio, fire-origin, taskforge); isoprobe, critic-coverage and slopfork are not portable |
| Projects: `new`, `init`, `params`, `play`, `build`, `sweep`, `compare`, `repeat`, code mods | built | the newcomer contract journey; `--no-cloud` journey 12 of 12 | |
| `run --on`: targets, leases, `ps`, `logs`, `stop`, `down`, `key set`, target plugins | built | fresh-droplet journeys 2026-10-15 with the installed binary; firewall re-pin on address change | `--on local` and code mods on a run host unexercised; prebuilt kits landed 2026-10-14 and need a journey |
| Edge, gateway, world server | built | 50-agent real run with zero edge refusals after the vsock half-close and 429 retry fixes (2026-10-14); guest forwarder drain after a client half-close with Unix-socket tests and one 10-agent native run on DigitalOcean g-16vcpu-64gb, sfo2 (S4: Unix-socket tests on a Mac, macOS, and the run, both 2026-10-21); gateway accounting and key-hygiene tests; gateway shutdown flushes queued call lines before the seal (`fdbcd2f`, `2da60dd`, gateway tests on a Mac 2026-10-22); per-connection `connections.jsonl` on the 100-agent run `r1022-025934` (DigitalOcean g-32vcpu-128gb, sfo2, 2026-10-22): 43,735 connections, 0 connection refusals, no edge idle close; 8,842 model-call connections held 5 s after the client closed (the forwarder's vsock drain, not a client keep-alive); edge `keepalive_idle_ms` (1 s) frees such slots, local burst test 4 of 8 refused before, 0 after (macOS, 2026-10-23), not yet on a DO run | native transport acceptance through vsock (S4) |
| Records, replay, Witness | built | exact replay on every proven run; the Witness bound to native 50-agent verdicts | M1 strict records and M6 public contracts in the migration ledger |
| Live API: collector, server, Grafana | built | followed real runs live; the viewer's oracle checks the snapshot reducer | |
| World state record (`world/state.jsonl`, `/state?at=n`, #8 A12) | built 2026-10-17 | replay compares snapshot digests (record test); tic-tac-toe end to end through world server, collector and provider for every move; pixels at 100 agents within the R9 budget on a shared Mac (`notes/LOG.md` 2026-10-17) | Witness replay comparison; native runs need a kit with the new SDK; live numbers from E2E-2 |
| Guest images | built with Nix | reproducible across rebuilds and fresh hosts, booted 1-, 3- and 50-agent runs | aarch64 images; the Docker-built `openswarm-guest:dev` remains the development image |
| Native artifact verification handoff | built 2026-10-18; full helper verification feeds the launcher's cache | three paired ten-agent trials on six fresh DigitalOcean hosts, fixed eight concurrent STARTs, identical images/specification, exact work/replay and 72 VM STOP readbacks; [experiment](../e2e/performance/image-verification-ab/DESIGN.md), details in `notes/LOG.md` | full RM-0005 acceptance remains separate; three pairs are a diagnostic estimate, not a general workload speedup |
| Bounded parallel native artifact verification | built 2026-10-19; up to four joined workers, every check preserved, private startup profiles default off | three paired ten-agent trials on six fresh sfo2 hosts: median paired verification reduction 48.19%, registration reduction 17.12%; 1,800 model calls, exact replay and 72 VM STOP readbacks; [design](../e2e/performance/startup-profile/DESIGN.md), details in `notes/LOG.md` | broader performance acceptance; full workflow timings remain variable |
| Kit resource profile admission | built 2026-10-19; guest recipes use the verified pinned kit template | two fresh ten-agent runs with world quotas 0.5 and 1.0 CPU, matched admission/configuration and root VM readbacks, 600 model calls, exact replay and 24 VM STOP readbacks; [diagnostic design](../e2e/performance/startup-profile/WORLD_QUOTA.md) | production world quota unchanged; broader CPU-quota evidence and pre-connection startup attribution |
| Registration SSH finalization | built 2026-10-19; three final controller requests combined with the same ordered checks; fixed egress and execute startup profiles default off | two diagnostic pairs in A/B then B/A order on four fresh matched sfo2 hosts; median paired finalization reduction 63.194%, 1,200 model calls, exact replay and 48 VM STOP readbacks; repeat evidence | repeat conjunction prediction failed: finalization saved 2.289 s but complete registration was 1.682% slower; registration benefit is not stable; the helper-factory follow-up has one diagnostic pair |
| Native helper CPU and factory profiling | built 2026-10-21; one CPU reserved and fully charged by admission, factory profiling opt-in | one fresh-host B/A diagnostic with every verification/sync preserved, followed by correctness and admission gates; publication record | original ABBA incomplete; density, aggregate throughput and replicated current-main speedup remain untested |
| Recovery before execute ended (S1b) | built 2026-10-21 | scripted-SSH host tests; native fault cases on DigitalOcean g-16vcpu-64gb, sfo2, 2026-10-21 and 2026-10-22, one through the public CLI and the rest through `openswarm-host` ([ledger](PRODUCT_ROADMAP.md#shipping-ledger)) | the S1b items the ledger lists |
| Probe summary and required probe sets (S2) | built 2026-10-21 | process rehearsal terminal and report agree; Apple 8-VM 208 passed; native 3 agents 118 passed, 0 missing in an inert mock run (DigitalOcean g-16vcpu-64gb, sfo2, 2026-10-21) | typed summaries for workload, replay, model calls and cleanup; typed skip; native failed-probe journey |
| Run heartbeat, stalled clients, carried viewer (S7) | built 2026-10-21; `finished` class 2026-10-22 | offline replays of two chaos100 exports; one 10-agent native run's `ps` samples (DigitalOcean g-16vcpu-64gb, sfo2, 2026-10-21); the probe replayed on the 100-agent `r1021-212747` export at 01:49:40Z (DigitalOcean g-32vcpu-128gb, 2026-10-22): 6 finished, 0 stalled where the live run flagged 6 stalled; installed binary serving the viewer outside the checkout; 100-agent live run `r1022-025934` (DigitalOcean g-32vcpu-128gb, sfo2, 2026-10-22): 89 `ps` samples, 0 stalled, 41 finished; the viewer's SSH mirror pulled the record through the close (rendering not checked) | a stalled client on a live native run; the viewer drawing a live native run over its SSH mirror; accessibility; prebuilt images |
| Installer and release | not built | | product roadmap S7 |
| Security audit | not done | | after the migration gates |

## On-host data-pipeline profiling

The incremental metrics candidate
remains off main. On 2026-10-22, its large-history component comparison passed
CPU/read reduction gates, but six native pairs on an owned DigitalOcean sfo2
host did not bound p95 interference below 5%. Every arm completed its declared
work and replay; unchanged throughput does not resolve latency uncertainty.

The subsequent instrumentation pilot
completed all twelve fixed native pairs on 2026-10-22 with passing correctness
checks. Its latency confidence gate also failed. The traces are not qualified
for causal latency attribution; fixed-fixture viewer transfer profiling is next.
All owned campaign cloud resources are verified absent.


The 2026-10-21 publication and profiling record
separates required durable capture from optional observation. Gateway body
capture, direct Witness journals, incremental progress, the optional metrics
exporter and the live-view sender have source-pinned component measurements.
Large concurrent body capture, repeated exporter parsing and viewer append
processing are optimization targets. These are synthetic, warm-cache component
results, with no measured live-swarm slowdown or new native isolation acceptance.
World-state production and periodic statistics on the sequencer remain unmeasured.

## Numbers worth knowing

Measurements from `notes/LOG.md`, dated, on the hosts named. Single observations unless a paired design is stated;
none establishes the full performance acceptance gates.

| What | Measured | When, where |
|---|---|---|
| `play`, mapnet, 50 scripted agents, 420 s simulated | 2.2 to 4.0 s wall | 2026-10-15, aarch64 Ubuntu, 96 cores (three captures) |
| kit build on a fresh droplet | 395 s | 2026-10-15, DigitalOcean x86_64 |
| cold `run --on`, 5 agents, kit build included | about 18 min | 2026-10-15, DigitalOcean |
| 50 Firecracker guests, serial cold start | about 9 min | 2026-10-14, g-40vcpu-160gb |
| 50 real Nanocodex agents, mapnet, 15 min of play | 3,039 model calls, 0 edge refusals, replay match | 2026-10-14, g-40vcpu-160gb |
| `release` build of `openswarm` | 3 min 02 s | 2026-10-15, aarch64, 12 jobs |
| Ten-agent START to last retained Ready, verified artifact handoff, three pairs | median paired reduction 2.758 s (42.50%); including live-world START, 8.974 s (66.97%); full workflow results mixed | 2026-10-18, six fresh DigitalOcean g-16vcpu-64gb hosts, sfo2; same images and eight concurrent STARTs |
| Native registration, bounded parallel artifact checks, three pairs | median paired reduction 7.359 s (17.12%); verification intervals 7.462 s (48.19%); full workflow paired results mixed | 2026-10-19, six fresh DigitalOcean g-16vcpu-64gb hosts, sfo2; identical CPU identities, images and workload |
| World CPU quota 0.5 to 1.0, one diagnostic pair | Hello receive 1.066 to 0.469 s (55.99% lower); engine construction 1.182 to 0.634 s (46.35% lower); service-to-API interval 28.389 to 28.339 s | 2026-10-19, two fresh DigitalOcean g-16vcpu-64gb hosts, sfo2; identical binaries, images and CPU identities; production quota unchanged |
| Registration SSH finalization, two diagnostic pairs | median paired reduction 63.194% (range 62.572 to 63.816%); complete registration median reduction 1.4728% (range -1.682 to 4.628%), with mixed signs | 2026-10-19, four fresh DigitalOcean g-16vcpu-64gb hosts, sfo2, A/B then B/A; matching CPU identities, full kit manifests and workload; repeat limits |

## Where the ledgers are

- [`PRODUCT_ROADMAP.md`](PRODUCT_ROADMAP.md): the active shipping order S0 to S11 and its shipping ledger with
  commits and test counts.
- [`RUST_MIGRATION.md`](RUST_MIGRATION.md#gate-ledger): the migration gates M0 to M8 and what each has.
- [`WORLD_UX.md`](WORLD_UX.md): the researcher-path design and its dated status blocks, slice by slice.
- `HANDOFF.md`: the latest continuation checkpoint with source pins.
- `notes/LOG.md`: every slice's commit, commands, receipts and limits, newest last.
