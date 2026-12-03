# Exact byte-search preparation candidate

## Objective and hypothesis

The active optimization goal requires at least 20% lower primary response p50 and at least 10%
lower complete recording time against freshly fetched main, with CPU/other regressions within
10%, stable capture-off controls, zero lost records, required tests/review, a representative
native run with the viewer connected, qualifying publication and verified infrastructure cleanup.
An experiment alone does not complete that goal.

The preceding finalization diagnostic identified pending body work outside actual sync. Earlier
preparation attribution motivated examining the encoder. Main repeatedly uses a scalar byte-window
search in `bodies::keep` and `server::redact`. The candidate uses the existing locked memchr 2.8.3
package for exact byte search and copies unmatched spans in bulk when replacement is required.
The hypothesis is reduced preparation work on large key-absent bodies, with no change to worker
count, input queue, recording lifetime or flush ordering. This is an alternative to changing the
experimental pool's depth; the pool is not part of this candidate.

Empty keys remain no-ops. Leftmost non-overlapping replacements are byte-for-byte equivalent,
including invalid UTF-8, adjacent matches and repeated-prefix keys; replacement text is not
rescanned. No-match `Bytes` storage remains shared. All whole-line and per-side redaction checks,
cut-prefix removal, bounds, writes, syncs, cancellation and accounting remain present. The direct
dependency reuses the existing locked package version and checksum.

## Fixed component comparison

A is freshly fetched main `60b3f13e30aa69707b0afb266c7d392f813f32a7`, including the latest viewer
fix. B adds only the search candidate, semantic regressions and experiment documentation.
Freeze full source and release-binary hashes before timing. The gateway matrix harness is identical.

One fresh owned sfo2 g-16vcpu-64gb Linux host, ext4, Rust 1.94.1 and a three-hour TTL.
Gateway tests, Clippy, warnings-denied documentation, pinned formatting and both release builds
finish before timing. The separate scalar/search microprofile is diagnostic only and finishes
before the component matrices. No other owned workload, tracing or viewer transfer overlaps timing.

Run A/B/B/A/B/A/A/B, eight matrices and 128 arms: 18,432 synthetic calls, 16,384 scored and
2,048 warmup. Each matrix has 4 KiB/256 KiB, concurrency one/ten, capture off/on/on/off, with
16 warmup and 128 scored calls per arm. Average matching arms within each matrix; use four
paired B/A percentage changes with pairs (0,1), (3,2), (5,4), (6,7). Retain all arms and failures.
The primary condition is 256 KiB, concurrency ten, capture on. Predeclare qualification gates:

- Primary p50 median reduction at least 20%, improving in at least three of four pairs.
- Primary complete sealed/projected batch median reduction at least 10%, improving in at least
  three of four pairs. The endpoint includes final drain and disk sync, not just response delivery.
- Every condition's complete process CPU median regression at most 10%; primary p95 at most 10%.
- Other capture-on conditions' p50, p95 and complete-batch median regressions at most 10%.
- Every capture-off condition's absolute p50 and complete-batch median change at most 10%.
- Primary capture-on/off p50 ratio median reduction at least 15%, improving in three of four pairs.
- Exact responses, accounting, private/public bodies, projections and owned-directory cleanup;
  zero drops/stops. Differential redaction, bounds, cancellation and durability tests pass.

These fixed engineering thresholds are not statistical confidence intervals. CPU includes the
synthetic upstream/clients and clock-tick quantization. No retuning, selective arms or passing-run
selection. A failed candidate redirects the active goal; it does not relax thresholds. A successful
component comparison still requires current-main integration checks, independent trust-boundary
review and representative native verification before shipping. If runtime changes on main affect
the measurement, refresh and repeat the relevant comparison with newly pinned sources.

## Stricter control confirmation

The follow-up allocation is sixteen matrices: the original eight-matrix order repeated twice,
with the same source-pinned A/B release binaries and unchanged harness. This produces eight
adjacent matched pairs, 256 arms and 36,864 calls, including 32,768 scored and 4,096 warmup.
Full validation finishes before the comparison; owned workload quiescence is checked before
every matrix. No build, viewer transfer or polling overlaps the timed allocation.

All original engineering thresholds remain. Primary p50, complete batch and normalized p50
must each improve in at least six of eight pairs. Every capture-off condition additionally
requires absolute median paired p95 change at most 10%, alongside the original p50 and complete
batch controls. Exact records, source/binary pins and directory cleanup remain mandatory.
The full allocation is retained once, without selective arms or passing-run selection. Original
observations remain evidence even when this stricter confirmation qualifies. The dated work log
owns the motivation, actual results and limitations of both comparisons.

## Native and publication gate

Preserve other agents' infrastructure and changes. A qualifying candidate proceeds through the
repository's required Rust/SDK/legacy checks and a real Linux/KVM CLI journey with exact replay,
recording reconciliation and verified guest/host cleanup. Connect the live viewer for that native
run; synthetic component matrices do not create a guest run. Retain the selected native workload,
source/kit pins and evidence; a fake provider is not an isolation result. Production code is
published only after these gates pass. Use fresh main integration and fast-forward publication,
never replace other agents' work. Clean up owned cloud resources with provider/key/SSH readback.
