# First-use image verification experiment

Prepared 2026-10-18 on a Mac. This is a focused native diagnostic experiment;
the complete RM-0005 performance acceptance campaign remains separate.

## Question and prediction

Does retaining the helper's verified file identity for launcher staging reduce
the elapsed time to start the same ten-agent workload? Arm A repeats the launcher's
first-use whole-image hash. Arm B reuses the identity established by the helper's
successful content verification, with identity changes still failing closed or
requiring revalidation. Both retain all integrity checks and eight concurrent
agent START requests. Only the verification handoff differs.

Prediction: B reduces agent first-START-to-last-Ready time and first-use staging
time. The previous 2026-10-16 run on DigitalOcean, `r1016-224512`, had an agent
Ready envelope of 6,550 ms and approximately 4,070 ms staging for its first eight
agents. That staging interval also contains lock waiting and mounting. It is an
upper-bound opportunity, not an expected 4-second saving or prior A/B result.

## Fixed workload

`openswarm.toml` is a byte-for-byte copy of the prior retained specification,
SHA-256 `29834c9367898663e22962c441a513546239a75535bfb972167c6e3a3817c8f0`.
It runs Echo seed 1, ten agents, three command episodes per agent, one vCPU and
576 MiB per agent, `start_parallel = 8`, and the finite benchmark command:

```text
/usr/local/bin/swarm benchmark {agent} 10 {episode} {model}
```

The model is `gpt-6-luna`. The existing benchmark recipe requests default service
tier, reasoning effort none, nonstreaming responses, and at most 128 output tokens.
Each complete run has 300 successful decisions, 3,000 pings, 120 messages, 600
deliveries, 300 views and 300 waits. The existing invalid-decision retry bound is
12 attempts per episode, at most 360 calls per run. Bodies stay enabled only for
the existing offline exact-work verifier. Report generation opens no body or key
file. Model outputs and timings remain stochastic; startup is the primary result.

The prior supported invocation was `./openswarm run --on do --ttl 90m` from
the retained experiment directory; `./openswarm down --on do` was separate. The
new performance NativeBudget path is not required and must not be bypassed.

## Allocation and cache treatment

Run three pairs in the fixed order A/B, B/A, A/B. Every trial gets a fresh helper
process and fresh VMs. Hash and retain both arm binaries, source revisions,
compiler/build flags, the identical kernel/guest/world image files, effective
specification, machine profile, run identifier, helper process identity and host
boot identifier before interpreting the comparison. Images must be built once
and used by both arms; separately rebuilt ext4 images can differ despite matching
source. Keep all instrumentation and live visualization settings identical.

Prepare one clean snapshot containing both pinned kits before provider keys or
run registration. Run one fresh DigitalOcean g-16vcpu-64gb host in sfo2 per trial,
serially, from that snapshot. Report the additional machine-to-machine variance.
This avoids unsupported same-host second registration with fixed service UIDs.
Never delete or rewrite registration state to bypass an ownership check. Hosts
are dedicated to this experiment; Claude's host and build directories remain
outside its scope.

The shared `ops.py provision --region` option selects the location declared in a
fresh campaign intent and defaults to `sfo2`. Machine size remains
`g-16vcpu-64gb`; the lease duration remains explicit in that campaign.

Use the ordinary helper artifact-verification pass before START in both arms.
This naturally reads the image data and defines the cache treatment. Do not drop
host caches between verification and START; do not perform an extra arm-specific
warmup. Record setup timings separately so moving work before START cannot be
mistaken for eliminating it. No build, image transfer or archive backfill may
overlap scored startup. If first-use or helper freshness cannot be established,
retain the trial as invalid rather than relabeling it a warm run.

The campaign has exactly six scheduled trials and no replacement sampling. Three
pairs contain 1,800 nominal live calls, at most 2,160 under existing retry bounds.
Host lease/spend limits belong in the concrete launch record. A failed or
incomplete attempt remains in evidence. Stop the campaign for integrity, cleanup,
workload or retention failure. Any later campaign requires a separate allocation;
its results cannot silently replace failed observations here.

## Endpoints and interpretation

The primary endpoint is the minimum controller agent `start_sent_ms` to the
maximum helper agent `ready_ms`. Every Ready diagnostic must join by exact handle
to a retained root Ready fact. Existing receipts use host Unix milliseconds;
`ready_ms` is sampled after retaining Ready, not the durable-write completion
instant itself. Report this as a retained-Ready diagnostic interval, not an aligned
monotonic performance-clock measurement. An existing same-clock monotonic metric
is preferable if both arms produce it; never mix definitions across arms.

Report the wider live-world START-send to last agent retained Ready interval
beside the primary value. It includes the live-world startup before agent STARTs
and avoids hiding work moved outside the agent interval. This was 13,593 ms in
the 2026-10-16 retained run. It is not controller execution start: that precise
marker is absent from the existing receipt. Do not mix local orchestration clocks
with host diagnostic clocks to invent it.

Other endpoints are agent first START to maximum START reply, each agent's staging
interval, live-world START to Ready, replay-world registered to Ready, Witness
open to close, execute/export/close workflow phases, and full ordinary invocation
wall time. The replay world may lack controller START-send evidence; that missing
endpoint remains unavailable. Negative reconstructed stage deltas are retained
raw and excluded from usable stage statistics, never clamped.

For each pair, report A minus B in milliseconds and the reduction relative to A.
Report all six raw primary values and the median of the three paired differences.
Do not pool individual VMs as independent experimental replicates. Three pairs
support an initial effect estimate, not a tight confidence interval. Model work
latency is secondary because it includes upstream variation unrelated to hashing.

## Evidence and live view

Open the native lab visualization before the first workload and connect its data
source to the owned host/run. Verify run ID and source host in the visible view.
Keep equivalent collector/read settings in both arms. Retain screenshots or view
connection receipts as usability evidence; they do not replace lifecycle records.

Each run must export successfully, verify all manifest member hashes, pass the
existing `workload/native_evidence.py` exact-work/lifecycle verifier, match replay,
and prove all twelve VM STOP readbacks. A run with missing evidence contributes no
speedup claim. Retain all failures, local exports and cleanup receipts before
deliberate down. Cloud deletion needs provider and independent SSH readbacks.

After all measured phases and the audit, `archive_trial.py` retains the standard
screened `public/` and `live/` archive. It checks the trial's export hashes and
host/lease identity, makes a separate verified copy on that host, then uses the
collector's explicit archive flag and the ordinary upload grant and sealed
notice. The complete private native export remains local under its original
manifest; the archive does not replace it. The frozen specification and measured
workflow remain unchanged.

Before upload, a new lease-local `openswarm/<run>-retention/plan.json` records the
existing RID for the ordinary cloud teardown gate. A failed retention attempt
therefore leaves that RID expected. Successful retention requires the archive's
secured-RID readback and a streamed SHA-256 check of its stored bundle, then
retains the push receipt beside the marker for the gate's store fallback. Each
attempt has a new output directory; prior receipts are preserved.

`analyze.py extract` computes timings from primary receipts rather than the older
`start-timings.json` aggregation. The latter had an envelope bug in the retained
run. Extraction checks consumed files against a caller-pinned export manifest,
joins Ready facts and STOP evidence, and retains input hashes. The existing smoke
verifier supplies the independent exact workload result. Extraction alone does not
establish complete performance acceptance or host isolation.

```sh
python3 -IB src/e2e/performance/image-verification-ab/analyze.py extract \
  --export "$EXPORT" --manifest-sha256 "$MANIFEST_SHA256" \
  --run-id "$RUN_ID" --arm A --pair 1 --order 1 \
  --smoke-report "$SMOKE_CHECK/report.json" \
  --run-record "$RUN_RECORD" --host-receipts "$HOST_RECEIPTS" \
  --output "$EVIDENCE/trial-1-A.json"

python3 -IB src/e2e/performance/image-verification-ab/analyze.py compare \
  --output "$EVIDENCE/comparison.json" "$EVIDENCE"/trial-*.json
```

Outputs are created exclusively. Failed extraction writes a bounded failure
record to the requested new path; no existing result or failed attempt is
overwritten. The comparison refuses missing pairs, wrong order, mismatched
spec/image pins or missing independent workload verification.
