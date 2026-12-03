# Body-writer stage attribution

## Question

Does preparation dominate the single writer's service time, with queued work explaining the
longer final drain in the preceding [comparison](BODY_WORKER.md)? This is a synthetic component
experiment, not an lab task/model experiment or native isolation test.

## Frozen allocation and interpretation

One fresh owned sfo2 g-16vcpu-64gb Linux host with a three-hour TTL, Rust 1.94.1,
revision/feature-specific outputs, and no competing build or viewer transfer during timing.
A is main `e385ae8887f08d9978e32e5b9fe42c007a9e2dac`. B is the previous single-writer
candidate integrated with that main plus compile-time-only attribution. P is exactly B with
`body-profile` enabled. All three source/binary identities are pinned before timed work.

Run six complete unchanged-workload matrices in A/B/P/P/B/A order: 96 arms, 13,824 calls,
12,288 scored and 1,536 warmup. Existing exact response, durable accounting, private/public
body parity, projection and cleanup checks remain. Every arm has 16 warmup and 128 scored
calls; conditions are 4 KiB/256 KiB, concurrency one/ten and capture off/on/on/off.
No paid calls or guests run; the saved guest viewer on port 8832 remains separate.

P adds cumulative count, summed wall nanoseconds and maximum wall nanoseconds for owned input
copy, enqueue, ready-to-dequeue pending time, preparation, private writes, public writes,
private flush/sync and caller flush waiting. Counters contain no text, key, call identity or
per-call allocation. Read before scoring after warmup barriers and after final projection
barriers; subtract counts and sums. Maximum values include warmup. Each scored capture-on
stage other than flush/sync must count exactly 128 calls; capture-off must count zero.
Pending includes capacity waiting plus residence/scheduling and is not pure queue residence.
Enqueue measures the whole enqueue method, including retry sleeps. Waits overlap across calls;
no sum of overlapping stage times is presented as end-to-end latency. Sync timing covers normal
flush requests; error-stop sync is excluded, and any recording stop invalidates the experiment.

The primary condition remains 256 KiB, concurrency ten, capture enabled. Average matching
arm values within each matrix. For instrumentation overhead compare adjacent B/P and P/B
pairs, then median paired percentage change. At most 10% change in either direction for
primary full-response p50 and complete batch is the instrumentation validity gate. Larger
perturbation makes wall-time attribution exploratory rather than quantitative. CPU overhead
is reported independently; CPU includes synthetic clients and upstream.

Predict preparation exceeds 70% of measured serial writer service (preparation + private/public
writes + normal sync) in both P matrices. Predict mean pending per call exceeds mean preparation
per call in both. Report final recording drain as complete sealed/projected batch minus call-task
drain, without attributing all of that interval exclusively to the body writer. The outer A/B
pairs test whether the prior response/drain tradeoff repeats on the fresh host; capture-off
controls and all conditions remain visible. No optimization is selected or published from a
primary response median alone. This diagnostic has no production-publication gate.

## Evidence and next decision

Keep source bundles, commands, raw logs/samples, counter snapshots, independent review and
provider/key/SSH cleanup readbacks. Failed attempts remain intact. Any retry states its reason
before execution. If preparation dominates, design bounded parallel preparation with ordered
writes; if writes/sync dominate, investigate those without removing durability. If instrumentation
perturbs the workload or controls drift materially, report that limitation before causal claims.
The experimental candidate remains off main; a subsequent optimization requires its own
matched comparison and correctness gates.
