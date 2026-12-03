# Registration SSH finalization, reversed repeat

This 2026-10-19 repeat answers whether the targeted saving from the
[first pair](../ssh-finalization/DESIGN.md) repeats when candidate B runs before
baseline A. The owner requested another run after the first result. This is a
new bounded allocation; the first pair and its exhausted allocation remain
unchanged. Production behavior does not change in this repeat.

## Fixed question and decision

A runs controller `88fb83eeb676b8bf340dec1879ff6e3f589b0b36`, with three
final registration SSH requests. B runs
`4c5c5984a3f1a9f5d372858f7c137a061dd5e018`, with those same ordered checks
in one request. Both have identical optional diagnostics enabled. The complete
runtime inventories may differ only at src/host/oswhost/workflow.py.

The prospective prediction remains at least 1.5 seconds saved in the sum of
the finalization request durations, and lower complete registration duration.
Every run must first pass the native, profile, retention and cleanup gates.
Negative and failed results remain part of this allocation. The prior result,
SHA-256 `68e7b7a42b3ab302cdc3d56f388f8e23e229a0c98ed89d51d06fb66ae663d0b9`,
is retained unchanged. The two pairs can be summarized descriptively, including
both signed differences. Neither two pairs nor favorable secondary timings
establish broad performance acceptance or complete RM-0005.

The primary metric uses controller monotonic intervals. Helper and world
intervals retain their own clock origins; nested spans are not added. Secondary
metrics include complete registration, direct workflow commands, helper factory
preparation, helper admission to live-world START, world readiness, and the
already instrumented provider egress and four pre-controller execute requests.
Complete execute includes the workload and completion polling.

## Inputs and allocation

One new builder makes the identical native revision
`939bd511d2c5c8fa584561af10fa6d76b0e28fa3`, with locked guest-image inputs.
The new kit is fully verified before one clean snapshot is made. All native
artifact hashes must match the previous kit, and both trial arms must use this
same new kit and snapshot. CPU quotas and concurrency stay unchanged.

The ten-agent Echo workload is
`../image-verification-ab/openswarm.toml`, SHA-256
`29834c9367898663e22962c441a513546239a75535bfb972167c6e3a3817c8f0`.
Each run performs three episodes and exactly 300 model calls. The allocation
is 600 nominal calls, at most 720 including the existing retry allowance.
There is no pilot, third trial, replacement workload or extra retry allocation.

| Order | Arm and run | Lease |
| --- | --- | --- |
| 1 | B, `imgab101951b` | `imgabsshr1` |
| 2 | A, `imgab101952a` | `imgabsshr2` |

Evidence lives under `.runs/ssh-finalization-repeat`; cloud ownership lives
under `.runs/ssh-finalization-repeat-cloud`. The builder is `imgabsshrbuild`
with a four-hour lease. Each trial has a 90-minute lease, with at least 30
minutes remaining immediately before execution. All three hosts are owned
DigitalOcean g-16vcpu-64gb machines in sfo2. Trials require distinct fresh boot
IDs, kernel 6.8.0-142-generic, KVM, sixteen matching CPU identities and no
preexisting deployments or runtime processes. The builder receives no model
key and runs no workload. The prior machines and snapshot are already deleted.

## Execution and retention gates

The controller trees, driver, analyzers, operator, external cloud implementation,
viewer, source inventories, kit, workload and independent verifier are pinned
before the workloads. The established exact-work/model-order, export-member
hash, replay, twelve VM STOP and complete-profile checks remain mandatory.
Missing, truncated or dropped diagnostics prevent a timing comparison.

Preparation connects the live viewer on verified-free loopback port 8831 and
pauses before execution for a visible host/run check. Existing services on
8818, 8819, 8820 and 8830 remain untouched. Retained replay projection timestamps
are display approximations and never performance measurements.

The second host starts only after the first has accepted audits, a secured
archive with verified downloaded hash, and independently verified host removal.
All failures and original exports are retained. Retention-only recovery may
preserve and secure the same audited run, but must never repeat its workload.
All owned hosts and the new snapshot are deleted with provider readbacks;
hosts also require independent SSH absence. No other agent's resources change.
