# Helper CPU quota diagnostic

Prepared 2026-10-21 after the single helper-factory pilot on source `dcda490`.
This is the one conditional hypothesis allocated by
`../helper-factory/DESIGN.md`, not an additional campaign allocation.

## Evidence and hypothesis

Pilot `imgab102111a` measured NativeFactoryLoad at 10.504782064 seconds,
including 9.050782518 seconds of complete target verification (86.1587%),
1.349953168 seconds of copying, and 0.101599916 seconds across the three
sync operations. Dispatch, return and other remainder were small. These are
elapsed intervals, not CPU or throttling measurements.

The registered helper cap is 50% CPU. Increasing it to 100% may reduce
verification and preparation latency while preserving all integrity and
durability operations. The treatment reserves an additional half CPU per
deployment; density and aggregate throughput are not tested here.

The pilot workload, native audit and startup audit passed. The local wrapper
then collided with its analyzer's output filename. The failure is retained;
an offline repeat of the exact pinned analyzer into a separate directory
returned success and byte-identical analysis. No workload was repeated.
The factory audit binds that recovery explicitly. Independent review and
secured retention precede comparison acceptance.

## Frozen prediction and allocation

Primary prediction: NativeFactoryLoad decreases by at least 25% in each
matched pair, A/B followed by B/A. Verification elapsed time must decrease
in both pairs. Report absolute savings and every pair separately; no pooling
can hide a failed pair. Report full helper preparation, registration,
START/Ready and direct workflow timings as secondary endpoints without
attributing model latency or controller polling to the quota change.

Four fresh g-16vcpu-64gb/sfo2 hosts run serially, with independent provider
and SSH teardown readback between trials:

| Order | Arm | Run | Lease |
| --- | --- | --- | --- |
| 1 | A, 50% | imgab102112a | imgabfac2a |
| 2 | B, 100% | imgab102113b | imgabfac3b |
| 3 | B, 100% | imgab102114b | imgabfac4b |
| 4 | A, 50% | imgab102115a | imgabfac5a |

The existing fixed ten-agent workload allows 300 nominal model calls per
trial, at most 360 including retries. Accepted runs require exactly 300.
No replacement trial, additional hypothesis or extension is allocated.

## Inputs and enforcement

Both variants retain all ten artifact bytes and their original binary source
revision `dcda490699ee2bcbcd812744ecb0b38a952005da`. Native kit packing changes
only `registration_template.caps.helper.cpu_quota_percent`, from 50 to 100.
The matching admission policies differ only at
`services.helper.cpu.quota_us`, from 50000 to 100000, with period 100000.
All other policy, template, image, spec, controller and profiling inputs match.

The second and final allocated builder, `imgabfacbuild2`, receives the original
kit over strict, separately authenticated SSH connections. A copy receipt
binds both leases, boots, the original build receipt and full verification on
both hosts. No key or run state is transferred. Native pack/verify produces
both variants on that clean host. The unused-host snapshot gate, security
checks and artifact equality remain required. No native rebuild is necessary.

The snapshot is shared by all four trials; kernel and CPU identities match.
No builds, tests, transfers or archival overlap measured workloads. Each
90-minute trial lease has at least 30 minutes left before execution. The
live viewer uses port 8832 and is checked against each exact run/host.

A bounded readback after run and before export binds the helper's actual
PID/start ticks/boot and service/slice membership, verifies the registered
quota and admission policy, and checks relevant ancestor CPU limits. It is
a point-in-time enforcement check, not a reconstruction of startup CPU use.

Native, startup, factory and quota audits all remain mandatory, along with
exact replay, all twelve independently stopped VMs, secured retention and
downloaded archive hash verification. The new wrapper uses distinct phase
receipt and analyzer-output filenames. Original pilot inputs remain frozen.

Publication additionally requires green applicable tests and independent
review. The pre-existing full-workspace polling failure remains unresolved
at this decision point, so no publication is authorized by pilot evidence alone.
