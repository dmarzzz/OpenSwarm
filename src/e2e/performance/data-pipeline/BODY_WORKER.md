# Body preparation on the bounded writer

## Question and authorization

Does preparing optional body records on the existing bounded writer reduce gateway response
latency without delaying complete recording or weakening its guarantees? The owner requested
preparations for the next experiment and publication, following the measured body-capture cost.
This is a continuation of the component profile, not an lab task/model experiment.
No paid model calls, untrusted guest code or native isolation claim is involved.

## Candidate and unchanged contracts

A is main `7d2c1f75d2ef7790310856db88d6760c5aab54cc`. B changes only where body encoding
and redaction execute: the existing single body-writer thread consumes owned input instead of
an already encoded line. The same 64-slot FIFO, enqueue deadline, private/public writes, file
caps, stop reasons and flush/sync barrier remain. Required accounting is unchanged. Raw input
stays in gateway memory; the key uses the existing zeroizing Secret type, never Debug or logs.
Input ownership adds bounded copies; saturated-queue waiting remains possible.

## Controlled experiment

One owned fresh Linux host, TTL three hours, no other workloads. Compile both exact committed
revisions before measurement, with Rust 1.94.1 and identical release settings. Run the unchanged
`gateway_pipeline_matrix` harness serially in A/B/B/A order. Each matrix has 16 arms and 2304
synthetic requests: 4 KiB and 256 KiB responses, concurrency one and ten, body capture
off/on/on/off. Four matrices total 9216 calls. Builds, tracing and viewers must not compete
with measured runs. Existing saved guest visualization stays available; these synthetic calls
have no guest world to display. Retain raw samples, source/binary/host hashes and failure output.

## Prediction and decision fixed before measurement

The primary condition is 256 KiB, concurrency ten, body capture enabled. Average the two
capture-on arm p50 values within each matrix; compare the adjacent A/B and B/A pairs. Predict
both pairs improve, with median paired full-response p50 reduction at least 20%. Complete
sealed/projected batch time must not regress more than 5% on the median paired comparison;
CPU through complete recording must not increase more than 10%. Other capture-on conditions
and capture-off controls must not regress more than 10% in median paired response p50.
These thresholds are engineering gates, not statistical confidence claims.

Every call, ledger settlement, private/public body, exact response bytes, projection and fixture
cleanup must reconcile as in the existing harness. Zero recording drops/stops are required.
Correctness tests cover owned-input lifetime, redaction/caps, errors, shutdown and public-copy
parity. Tests and independent trust-boundary review precede publication. A failed gate keeps
B off main; failures and the measured result remain evidence. The host is deleted with provider,
key and SSH readback after evidence download. Any rerun or changed design retains the original
attempt and states its reason before execution.

## Limits

The previous large concurrent result used fast synthetic SSE replies and warm caches; no
live-swarm slowdown was measured. CPU includes clients and synthetic upstream. The present
comparison remains a component experiment. Moving CPU onto one writer can trade executor
contention for a recording backlog; measuring final drain is mandatory. A better response
median alone cannot justify publication. Cold caches, machine density, real-provider latency,
world-state/statistics costs, exporter rescans and live-view transfers remain separate work.

## Recorded decision

The 2026-10-21 comparison failed the predeclared publication gates. Candidate
`1de88e26c103c0bae493873549fab64d6c14676b` remains experimental; production body
preparation stays on the existing path. The
work log
owns the measurements, source pins, retained failed attempts and cleanup.

The next hypothesis is that the single writer becomes the serialization bottleneck.
A follow-up should measure queue wait, preparation service time, write time and final
drain separately, outside the uninstrumented comparison. A bounded preparation pool
would need ordered output, byte and task bounds, cancellation and shutdown tests, and
redaction before any file write. No additional experiment or pool implementation is
claimed by this checkpoint. Capture-off drift in this comparison requires a tighter
control check before interpreting smaller effects.
