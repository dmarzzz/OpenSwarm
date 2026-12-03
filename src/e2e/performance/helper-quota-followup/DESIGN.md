# Helper quota follow-up diagnostic

Prepared 2026-10-21 before either follow-up workload. This is a separate,
prospective one-pair diagnostic using two remaining allocations from the
[original helper quota design](../helper-quota/DESIGN.md).

## Why the original campaign stopped

Original run `imgab102112a` completed its run, export and close commands, but
the required quota probe failed. Its direct workflow remains `ok: false`.
The original four-run A/B/B/A campaign is incomplete and cannot satisfy its
two-pair criterion. Its source, campaign, command receipts, failure and export
remain unchanged. Diagnostic retention does not make that campaign accepted.

The v1 probe assumed that the helper service leaf always exposes `cpu.max`.
The v2 probe distinguishes an existing quota file from an `ENOENT` leaf when
CPU control is not delegated to that leaf. The helper slice and both relevant
ancestors must still expose quota files. PID, start ticks, boot, membership,
controller availability, stable cgroup identity and effective limits remain
mandatory. Missing evidence is not treated as an unlimited quota.

## Question, prediction and allocation

The question is unchanged: does a helper cap of 100% instead of 50% reduce
NativeFactoryLoad while preserving every copy, hash, durability and security
operation? The prospective prediction for this one pair is at least a 25%
reduction in NativeFactoryLoad, with a decrease in complete Verify elapsed
time. Calculate each reduction as `(A - B) / A` despite B running first.
Report absolute values and savings. Registration, helper preparation,
START/Ready and direct workflow timings are secondary descriptive outcomes.

| Order | Arm | Run | Lease |
| --- | --- | --- | --- |
| 1 | B, 100% | imgab102113b | imgabfac3b |
| 2 | A, 50% | imgab102115a | imgabfac5a |

Both runs use fresh g-16vcpu-64gb/sfo2 hosts from snapshot `250783726`, the
unchanged native source `dcda490699ee2bcbcd812744ecb0b38a952005da`, frozen
controller, ten artifact hashes, ten-agent workload and profiling settings.
Only the original helper quota and matching admission-policy leaf differ
between arms. The host resolver remains the corresponding kit binary.
Kernel and all CPU identity fields must match the original first host and
each other; boot identities must be distinct. No workload runs on a builder.

Each run allows 300 nominal model calls and at most 360 including retries;
acceptance requires exactly 300. This allocation therefore permits 600 nominal
and at most 720 calls. Run `imgab102114b` is not part of this diagnostic.
No replacement trial, extra hypothesis or allocation extension is permitted.

## Evidence and gates

The new driver imports the unchanged original workflow functions into its own
globals. Its separate source inventory includes that original driver, every
transitive script, the new v2 quota reader and this design. The original
campaign and failure files are pinned explicitly. Before either setup, the
failed original host must have secured diagnostic retention with a verified
download hash and ordinary provider, SSH and local-key teardown readbacks.
The retention qualification must explicitly state that the campaign and
quota evidence were not accepted.

The second run additionally requires the first run's native, startup, factory
and v2 quota audits, complete export/member hashes, secured retention with a
downloaded hash, and verified ordinary cleanup. Both require exact replay,
all twelve independently stopped VMs, zero diagnostic loss and the original
factory coverage checks. The v2 live quota readback occurs after the measured
run and before export stops services. It describes enforcement at that point;
it does not measure startup CPU consumption or throttling.

The evidence root is `.runs/helper-quota-followup`, with the original owned
cloud root `.runs/helper-factory-cloud`. Viewer port 8832 is checked against
each exact host and run before execution. No builds, tests, transfers or
archival overlap measured workloads. Leases require at least 30 minutes of
remaining life before execution. First failures and unused allocations remain
recorded; execution never silently retries or replaces a workload.

## Interpretation limit

This one-pair criterion does not replace, complete or satisfy the original
two-pair prediction. It adds no production-default or publication authority,
even if its prediction passes. Any later shipping decision needs an explicit
decision beyond this diagnostic and applicable integration tests/review.
The extra half-core reservation may affect density; aggregate throughput,
deployment density and general performance are not established here.
