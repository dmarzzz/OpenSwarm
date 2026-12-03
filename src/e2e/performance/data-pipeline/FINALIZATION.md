# Finalization stage attribution

## Question and scope

The current-main two-worker repeat improved response latency but regressed complete recording.
Does the body flush barrier account for the candidate's longer shutdown, and is that barrier
mostly private-body sync or earlier queued work? The original failed optimization gates remain
unchanged. This is a diagnostic component experiment, not a publication qualification, native
isolation test or lab model experiment.

A is main `59094f1b6de15be1ebde5f254ea866fbf693b591` with compile-time-only finalization timers.
B adds the previously measured two-worker implementation from `b6b773b` to A. Source receipts
freeze both revisions before execution. AP and BP enable `finalize-profile` on A and B;
A and B omit it. Each revision/feature combination has its own release output and binary hash.
The input/correctness harness is identical across all four builds.

## Fixed allocation

One fresh owned sfo2 g-16vcpu-64gb Linux host, three-hour TTL, Rust 1.94.1, ext4. All tests and
four builds finish before timing; no other owned workload or viewer transfer overlaps timing.
Eight matrices run A/AP/BP/B/B/BP/AP/A: 128 arms, 18,432 calls, 16,384 scored and 2,048 warmup.
Each matrix retains the existing 16 arms: 4 KiB/256 KiB, concurrency one/ten, capture off/on/on/off,
16 warmup and 128 scored calls per arm. Exact responses, accounting, private/public recording,
projections and cleanup remain mandatory, with zero recording stops or drops. No guests or paid
model calls run; the saved guest viewer on port 8832 remains separate.

Average matching arms within each matrix. Instrumentation comparisons are (A0,AP1), (A7,AP6),
(B3,BP2), (B4,BP5). For each revision, the median of its two instrumented/uninstrumented percentage
changes must lie within plus or minus 10% for both primary response p50 and complete sealed/projected
batch. Primary means 256 KiB, concurrency ten, capture on. Both revisions must pass for quantitative
attribution. Report CPU and every other condition/control even if the primary gate passes; other
conditions are quantitative only when their corresponding p50 and batch changes also stay within 10%.
A failed validity gate makes timing attribution exploratory, not a reason to discard or repeat an arm.

Profiled candidate/baseline comparisons are (AP1,BP2) and (AP6,BP5). Unprofiled comparisons are
(A0,B3) and (A7,B4); their wider temporal separation is a limitation, not a replacement for the
preceding four-pair optimization gate. No speedup publication follows this diagnostic alone.

## Counters and interpretation

Timers retain only fixed-size atomic counts and summed wall nanoseconds. All timer calls compile
out without the feature. No bodies, keys, identities, logging, per-call tasks or dynamic metric
labels are added. Journal sync is timed during ordinary accounting as well as seal, so the
instrumentation validity comparison includes its effect on the request path. Other timers are
on finalization/flush paths. Only two quiescent snapshots around measured shutdown are subtracted;
warmup and earlier call-accounting counters are excluded from stage deltas.

Top-level disjoint stages are call drain, call-log flush, ledger seal and ledger close. Nested
ledger stages are body flush submission, acknowledgement wait, actual private-body sync, actor
seal, spend sync, spend read/reconciliation, seal append, journal sync, summary writing and
summary sync. A successful shutdown expects one of each stage, except zero body stages with
capture off and two summary syncs. Nested times must not be added as independent elapsed work.
The body acknowledgement interval includes earlier preparation/writes and scheduling; it is not
pure queue residence. Body submission plus acknowledgement encloses private-body sync. The
residual is earlier work/scheduling, not an exact preparation or write measurement. Summary
writing contains its two syncs; seal append contains journal sync. Actor seal excludes its actor
queue/admission wait. All security checks, ordered writes, timeouts and fsyncs remain present.

Prediction before timing: body submission plus acknowledgement exceeds 70% of total shutdown
in both BP primary matrices. If candidate shutdown exceeds baseline in both profiled pairs,
the body barrier's additional elapsed time also accounts for at least 70% of that shutdown
increase in both. Otherwise that excess-attribution prediction is unconfirmed. Within the body
barrier, report the measured sync and residual shares without a preselected winning mechanism.
A failed prediction redirects investigation to the measured call-log/ledger/summary stages.

Retain every failed attempt, source bundle, binary hash, raw arm and snapshot. No post-result
retuning or extra allocation. Independent code/evidence review precedes owned-resource teardown;
provider, local-key and SSH absence must read back. Findings and the next bounded hypothesis
belong in `notes/LOG.md`. Instrumentation and the candidate stay experimental.

The subsequent [exact byte-search candidate](BYTE_SEARCH.md) targets preparation work itself
under the active shipping goal; it does not change the experimental pool's queue depth.
