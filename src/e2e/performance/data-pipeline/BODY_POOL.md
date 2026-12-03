# Bounded parallel body preparation

## Hypothesis and candidate

Two fixed preparation workers feeding one ordered writer can reduce the backlog measured in
[stage attribution](BODY_ATTRIBUTION.md), while preserving complete recording and durability.
A is main `b1acb5d5564f257ff73a4e9a35069807baf76cb6`. B owns bounded input as in the rejected
single-writer candidate, but prepares at most two jobs concurrently. Every byte still passes
the original encoder/redactor. The single writer consumes results in FIFO order, checks the
same caps and failures, writes both copies and performs the same sync before a flush reply.
No later job dispatch crosses a pending flush marker. All preparation workers are owned and
joined, including on partial startup or writer failure. No task or thread is spawned per call.

The incoming queue remains 64 slots. There are at most two additional preparation/result slots,
versus one active slot in the earlier candidate, plus existing call-permit-bounded pending senders.
Each raw request, capped reply, key and encoded result retains its existing bound. Completed
out-of-order results cannot accumulate beyond those two slots. At most one additional job may
already be preparing when an earlier write reaches a cap; stopped recording still writes no
further body line. Optional recording failure never replaces required accounting failure rules.

## Frozen controlled comparison

One fresh owned sfo2 g-16vcpu-64gb Linux host, three-hour TTL, Rust 1.94.1, identical release
settings, revision-specific outputs and unchanged workload harness. All builds and checks finish
before timing. No viewer transfer, tracing or build overlaps measurements. No guests, paid model
calls or native isolation claim; the saved guest viewer on port 8832 remains separate.

Eight complete matrices run A/B/B/A/B/A/A/B. Each has 16 arms, 16 warmup plus 128 scored
calls per arm: 4 KiB/256 KiB, concurrency one/ten, capture off/on/on/off. Total 18,432 calls,
16,384 scored and 2,048 warmup. Pair indexes are (A0,B1), (A3,B2), (A5,B4), (A6,B7).
Average matching arm medians within each matrix, then compute each B/A percentage change and
the median of the four paired changes. Keep every raw arm and paired result.

The primary condition is 256 KiB, concurrency ten, capture on. Predeclare all publication gates:

- Primary response p50 improves in at least three of four pairs, with median reduction at least 20%.
- Primary complete sealed/projected batch has median regression at most 5%; primary complete
  process CPU regression is at most 10%. Final drain is included, never hidden behind response latency.
- The primary capture-on/off response-p50 ratio improves in at least three of four pairs, with
  median reduction at least 15%, to distinguish body effects from general host/binary variation.
- Every capture-off condition has absolute median paired response-p50 and complete-batch change
  at most 10%. A failed control gate makes the improvement unqualified, not a reason to omit controls.
- Other capture-on conditions have median response-p50 regression at most 10%.
- Exact responses, settlements, private/public bodies, projections and cleanup all reconcile,
  with zero drops/stops. Relevant correctness and independent trust-boundary review pass.

These are engineering gates, not statistical confidence claims. CPU includes synthetic clients
and upstream and retains clock-tick resolution. The prior control drift motivates more pairs and
the explicit capture-off validity gate. No retuning after results or cherry-picking passing pairs.
Any failed attempt remains evidence; a retry states its reason before execution. A passing
component result still requires integrated correctness gates before publication; it is not a
live-swarm throughput or native-security result. On failure, retain B on an experimental branch.

## Correctness and cleanup

Forced reverse completion must preserve FIFO, a flush must not pass prior work or dispatch later
work early, and workers must join on shutdown. Failed preparation must stop optional capture while
preserving the flush path and ledger behavior. Retain existing queue cancellation, redaction,
limits, file-failure and private/public parity tests. Source-pinned raw evidence and independent
review precede teardown. Delete only the owned host/firewall/key and verify provider, local-key
and SSH absence. Findings belong in the work log; no threshold changes are allowed after timing.

## Current-main integration repeat

Main advanced to `168733126757cca7730a6b0ce7734bb661611d19` with gateway call-log shutdown
barriers during publication validation. A fresh allocation compares that baseline against the
integrated pool candidate, pinned in the operator receipts. The candidate also contains a test-only
fake-Docker fixture writer fix; no fixture code runs in the performance harness.

Reuse the owned validation host only after its checks and both release builds finish. Repeat the
same eight matrices, pairings, 18,432-call budget, conditions, correctness checks and every
publication threshold above. Keep original evidence separate. This repeat evaluates the changed
main baseline; it is not a retry of the original passing performance comparison. Integrated
correctness must pass before timing, and the repeated performance gates must pass before shipping.

The next diagnostic is [finalization stage attribution](FINALIZATION.md); it does not relax
this comparison's publication gates.
