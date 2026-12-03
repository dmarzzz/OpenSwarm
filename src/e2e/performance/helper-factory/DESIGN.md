# Helper factory preparation diagnostics

Prepared 2026-10-21 from main `805f6cf4be0393f1000440eaacd3929052585d2c`.

## Question and bounded allocation

The preceding four accepted trials measured helper factory preparation between
12.087 and 15.176 seconds. The enclosing interval includes blocking-worker
dispatch and completion scheduling. Current native staging still copies,
syncs, changes permissions, syncs again, verifies the sealed target and syncs
the directory serially. The registered helper has a 50% CPU limit. These facts
do not identify the dominant cost or establish an optimization.

One instrumented ten-agent pilot separates scheduling, copying, durability and
verification before a single optimization is selected. Its fixed workload is
`../image-verification-ab/openswarm.toml`, SHA-256
`29834c9367898663e22962c441a513546239a75535bfb972167c6e3a3817c8f0`.
Run `imgab102111a` uses lease `imgabfacbuild1`, after all build and test processes
stop. It is never reused as a comparison host or snapshotted after registration.
The pilot makes 300 nominal model calls, at most 360 under the existing retry
allowance. A failed pilot is retained and not replaced.

If the pilot supports a concrete optimization, a separate prospective decision
freezes that change, prediction and source pins before comparison. At most four
comparison trials are allocated, in A/B then B/A order, on four fresh hosts.
They allow 1,200 nominal calls and at most 1,440 calls including retries. The
whole investigation is bounded to five workloads, 1,500 nominal calls and
1,800 calls including retries. No third hypothesis, replacement workload or
automatic extension belongs to this allocation. Instrumentation alone is not
a performance improvement.

## Ownership and matched conditions

Evidence belongs to `.runs/helper-factory/`; cloud ownership belongs to
`.runs/helper-factory-cloud/`. Leases start `imgabfac`. At most two dedicated
DigitalOcean g-16vcpu-64gb builders in sfo2 have four-hour leases. Comparison
hosts have 90-minute leases and at least 30 minutes remaining immediately
before workload execution. They run serially, with independent verified
teardown before the next trial. A clean second builder may create one shared
snapshot containing both fully verified comparison kits. No builder, image or
host from another campaign is reused or changed.

The prior frozen worktree and evidence remain unchanged. Fresh native builds
include current-main guest forwarding changes. Both comparison arms require
identical guest images, workload, controller, diagnostics, kernel and CPU
identities; a registered resource-budget change must be the explicitly frozen
independent variable if selected. Default quotas are otherwise unchanged.
Builds, test suites, transfers and archive work do not overlap measured runs.

The live viewer uses loopback port 8832 only after a free-port check. The exact
host/run is visibly checked before execution. Existing viewers and resources
remain outside this campaign. Local disk is constrained; native compilation
and large test outputs remain on the owned remote builder, and local retained
evidence must fit without deleting another task's files.

## Measurement and validation

Existing native and startup-profile checks remain strict and unchanged. A
separate bounded, default-off factory profile records fixed operation and
artifact classes without paths, commands, credentials or arbitrary text.
Worker dispatch, worker execution and the enclosing preparation retain their
own endpoints. Aggregated operation totals are not wall-clock intervals and
must not be added to overlapping enclosing spans.

Both comparison arms use the same instrumentation. Missing, failed, capped,
overflowed or incomplete diagnostics prevent the affected timing claim. A
profile is bound to the run, registered configuration, helper incarnation,
process and boot identity, and to the fully hashed native export. Existing
copy bounds, no-follow ownership checks, complete target verification,
permissions, durability, admission, readiness and teardown remain required.

Every workload requires exact work and model order, 300 calls, exact replay,
twelve independent VM STOP readbacks, complete export-member hashes, accepted
startup and factory profiles, secured archive retention and verified downloaded
hashes. All owned hosts and the optional snapshot are deleted with provider
readbacks; host cleanup also requires independent SSH absence. Failures remain
evidence and never become successful measurements through retries.

Publication of an optimization requires independent source review, relevant
tests and consistent paired improvement under the frozen prediction. Secondary
registration, START/Ready and full direct workflow timings remain visible;
variable model latency and polling prevent attributing their entire difference
to the change. These small experiments do not complete RM-0005 or general
performance acceptance. No follow-up automation is created.
