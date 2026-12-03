# Registration and world-readiness diagnostics

Prepared 2026-10-19 on a Mac, from main `5692d29`.

## Question and allocation

Which operations explain the previous campaign's approximately 44-second native
registration and the shared wait in the first world API requests? Private,
bounded diagnostics first separate those operations. Instrumentation itself is
not an optimization or a speed claim.

One instrumented pilot runs the unchanged ten-agent Echo workload from
`../image-verification-ab/openswarm.toml`. Its source SHA-256 is
`29834c9367898663e22962c441a513546239a75535bfb972167c6e3a3817c8f0`.
The pilot selects a single optimization hypothesis before the comparison arms
are frozen. Three pairs then run in A/B, B/A, A/B order, with identical diagnostics
in both arms. After interpreting that comparison, a separate two-run diagnostic
tests one further hypothesis. The maximum allocation is nine workload runs,
2,700 nominal model calls and 3,240 calls under the workload's existing retry
bound. Failures remain retained; there are no replacement trials in this
allocation. Additional allocation requires an explicit new design.

Hosts are dedicated DigitalOcean g-16vcpu-64gb machines in sfo2, with one fresh
host, helper and VM cohort per measured run. The diagnostic pilot may use the
initial builder after all builds stop; that host is never reused for a comparison
or snapshotted after registration. A second clean builder prepares the comparison
snapshot. At most two builders have four-hour leases; other trial hosts have
90-minute leases and run serially. Every resource is
recorded under `.runs/startup-profile-cloud/`, with lease names starting
`imgabprof`. Other operators' machines and checkouts are outside this campaign.
The existing lease watcher and verified teardown remain in force.

## Measurements

Registration records named client operation durations, separately from remote
verification, account planning, registration and service readiness durations.
Client SSH elapsed time includes connection and remote execution; those costs
must not be attributed to either component without separate evidence. Nested
intervals must not be summed as independent costs.

World diagnostics distinguish guest connection, engine initialization and API
acceptance, and retain bounded RPC operation/stage records. Helper diagnostics
separate first-Ready validation and retention. Durations use one process-local
monotonic clock. Guest and host clocks are not subtracted; these private records
do not claim the broader PERF_DATA contract or cross-domain clock alignment.
Missing terminal records, queue loss, capped output and write failures make the
affected breakdown unavailable, never zero. All arms enable the private switches
`OPENSWARM_SETUP_PROFILE=1`, `OPENSWARM_LIFECYCLE_STARTUP_PROFILE=1`, and
`OPENSWARM_WORLD_STARTUP_PROFILE=1`. The controller freezes its source scripts and
installs run-specific systemd environment drop-ins before registration. Detailed
profiling remains disabled for ordinary runs. Normal export stops registered
services before packing, so the helper final record is required in this campaign.

Primary comparison endpoints are the measured operation targeted by the frozen
hypothesis and full registration duration. Report agent first START to last
retained Ready, live-world START to last agent Ready, first successful world
requests, execution and full direct workflow durations beside them. This prevents
work moved into another phase from appearing eliminated. The old campaign's
wall-clock START/Ready diagnostics remain labeled as such.

The same pinned guest images, specification, host profile, instrumentation and
viewer settings serve both optimization arms. Source and binary hashes, kit
manifests, host boot and CPU identity are retained. Builds, transfer and archival
work do not overlap measured execution. Ordinary integrity verification defines
cache treatment in both arms; no arm-specific warmup or cache drop occurs.

## Gates and interpretation

Every completed trial must pass the existing exact workload verifier, replay,
all twelve VM STOP readbacks, export member hashes and archive retention before
verified host deletion. The viewer is opened and its host/run binding checked
before workload execution. All owned hosts and snapshots are deleted with
provider and independent readbacks after evidence retention.

The optimization is eligible for main only after independent source review,
focused and relevant workspace/SDK/legacy gates, clean diagnostics coverage and
consistent paired evidence without weakened integrity, readiness or cleanup.
Three pairs yield a diagnostic effect estimate, not broad performance acceptance
or a tight confidence interval. An unsuccessful hypothesis is reported and kept
out of main. A following experiment receives its own hypothesis and frozen inputs
before it starts.

## Frozen registration hypothesis, 2026-10-19

The instrumented pilot `imgab101911a` on the dedicated builder measured 44.343
seconds of registration. Three independent complete artifact verification passes
accounted for 15.571 seconds: kit verification, account planning and registration
sealing. Helper factory preparation separately took 11.888 seconds. The pilot
world profile needed an explicit supplemental readback because the exporter did
not include its optional file; the original failed profile audit is retained.
The fixed exporter is common to both comparison arms.

Hypothesis: hashing independent artifacts with at most four scoped, joined
workers reduces the three registration verification intervals by at least 30%
and full registration by at least 10%. Both arms still perform every pass and
every integrity, ownership, size, mode and link check. Results and failures retain
the original deterministic artifact order. No hash cache, digest reuse, buffer
change, helper factory change or guest image change belongs to this hypothesis.

Arm A is instrumented commit `cc8a852dc8dc68079316944cb9b7d3ae5d4600ba`.
Arm B adds bounded parallel verification and is pinned by the campaign receipt
after review and focused checks. The primary operation endpoint is the sum of
`kit.verify`, `accounts.hash-artifacts` and
`register.hash-artifacts` within registration. Compare this and full
registration within each of the three preallocated pairs. Transfer, preparation,
helper preparation, START/Ready and full workflow durations remain secondary
endpoints. A consistent paired effect, complete strict audits, independent review
and unchanged safety checks are required before publication. Prediction thresholds
describe the expected magnitude, not permission to ignore regressions elsewhere.
