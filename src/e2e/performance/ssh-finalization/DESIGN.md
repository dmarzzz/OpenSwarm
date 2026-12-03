# Registration SSH finalization, two-run diagnostic

Frozen allocation for the 2026-10-19 heartbeat continuation: one builder, one
clean snapshot and exactly two fresh trial hosts. The earlier startup-profile
nine-run allocation is exhausted and supplies no additional trial allowance.

## Question and intervention

Does combining the final three registration SSH requests reduce controller
registration time while preserving every identity, descriptor and world-drive
check? Arm A sends the existing controller-key installation, controller-identity
and descriptor-hash requests separately. Arm B performs the same ordered
checks in one `register.controller-finalize` request. Both controller sources
include identical optional timing instrumentation. Only
`src/host/oswhost/workflow.py` may differ between the frozen controller trees.
World-drive verification, when present, stays a separate unchanged request.

The primary interval is the sum of A's three controller request spans compared
with B's single request span. All spans use the controller monotonic clock;
remote work spans are reported separately and are not added to their enclosing
request spans. The prediction is at least 1.5 seconds less finalization time
and lower complete registration time,
based on the earlier roughly 1.2-second short SSH request measurements. This
prediction is prospective, not an observed result or an acceptance guarantee.

Secondary outcomes are complete registration, setup, execution and the sum of
the direct workflow commands, plus first agent START to last retained Ready,
world startup profiles and first successful world request timing. The ordinary
correctness and retention gates must pass independently of timing. One A/B pair
is diagnostic; host scheduling, storage and provider latency remain possible
confounders and prevent a broad performance claim.

## Fixed inputs and allocation

One native kit is built from
`939bd511d2c5c8fa584561af10fa6d76b0e28fa3` and verified before snapshotting.
Both arms use this exact kit digest, registration template and every artifact
hash. There is no second native build. Existing locked guest-image inputs are
retained; any reproduced image hash is checked rather than assumed. Neither
world CPU quota nor helper startup behavior changes.

The controller snapshots come from two committed revisions: common
instrumentation first, then the batching change. An immutable campaign binds
their source commits, complete runtime file sets and hashes, the single kit,
resolver, workload, harness, analyzers and viewer. The controller difference
allowlist contains only `src/host/oswhost/workflow.py`. Both arms enable setup,
helper and world startup diagnostics identically.

The workload is the existing ten-agent finite Echo spec at
`../image-verification-ab/openswarm.toml`, SHA-256
`29834c9367898663e22962c441a513546239a75535bfb972167c6e3a3817c8f0`:
three episodes per agent and 300 nominal live gpt-6-luna calls per run. The two
runs allocate 600 nominal calls, at most 720 with the existing retry allowance.
Both runs must satisfy the ordinary exact 300-call workload and model-order
audit. No workload pilot, replacement run, third trial or extra retry allocation
is permitted. A failed trial remains part of the allocation and stops scoring;
retention-only recovery must preserve the original failure and measured export.

| Order | Arm | Host |
| --- | --- | --- |
| 1 | A, separate requests, `imgab101941a` | `imgabssh1` |
| 2 | B, combined request, `imgab101942b` | `imgabssh2` |

## Resource and operation bounds

Evidence lives in `.runs/ssh-finalization` and leases in
`.runs/ssh-finalization-cloud`. The builder lease is `imgabsshbuild`; the
campaign numeric prefix is `10194`. The native build ref is
`codex/ssh-finalization-native-20261019` at the exact commit above.

The one disposable builder and both trial hosts are DigitalOcean
g-16vcpu-64gb in sfo2. The builder has a four-hour lease; trial leases are
90 minutes, with at least 30 minutes remaining before workload execution.
The builder receives no model key and runs no workload. Its native build and
tests finish before snapshot creation. Snapshot gates retain the reviewed
6.8.0-142-generic kernel, exact boot ID, KVM, sixteen CPUs, no registrations or
runtime processes, empty model-key/run locations, full native kit verification
and the existing bake seal/power-off/readback procedure.

Each trial starts from the same new snapshot with a distinct boot ID, empty
deployment state and no preexisting runtime. Hosts are not reused. Ordinary
setup verification supplies the same cache treatment in both arms; no extra
warmup, cache drop, build or archive overlaps a measured workflow. CPU identity
and host facts are retained for both trials. The former snapshot and all former
hosts are deleted and cannot serve this allocation.

Preparation starts the live viewer on an explicitly unused port, normally
8830, and pauses before execution. The operator opens it and verifies the exact
host and run before supplying `--view-confirmed`. The existing replay on port
8819 and unrelated port 8818 remain untouched.

### 2026-10-19 port amendment

The initial A preparation refused at the local port check because port 8820
was occupied by an unrelated mirrorkit Notion service, running since
2026-10-16. The refusal preceded operation-directory creation, trial-host
provisioning and workload execution. The original refusal remains retained.
The operator verified port 8830 was free; `campaign-v2.json` pins that port.
The allocation, controller sources, native kit, snapshot, workload and measured
intervals remain unchanged. No trial was replaced or added.

The next host starts only after the previous trial's native audit, complete
profile audit, archive secured/hash readback and verified host deletion.
Missing, truncated, mismatched or lost diagnostic evidence prevents a timing
breakdown. Native checks retain all export member hashes, exact workload,
replay match and twelve VM STOP readbacks. Results report both arms and all
failures without selective replacement. Each archive retains the original run
RID and export. All three hosts and the new snapshot are deleted with provider
readback and independent SSH absence, using the existing lease-owned gates.
