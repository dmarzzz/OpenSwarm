# Incremental metrics export

## Question and acceptance

The optional host exporter rereads complete Witness and gateway journals on every
five-second scrape. The treatment retains process-local aggregates and reads appended
bytes, while helper state is still recomputed from current files. The exporter is owned
by a separate deployment repository, under `scripts/openswarm_cloud/metrics/exporter.py`.

The large-history primary comparison requires at least 80% lower steady-state CPU
(parent plus child processes) and 90% fewer logical bytes read, for both unchanged and
append polls. The native comparison requires metrics-on response p95 at most 1.05 times
metrics-off and completed throughput at least 0.95 times metrics-off. These are separate
requirements. An idle component result does not prove native interference is absent.

## Reader contract

The source files are root-owned append-only journals. Counters are reconstructed on
restart, missing files, inode replacement, observed shrink, same-size edits and changed
prefix/boundary guards. Arbitrary same-inode truncate-and-regrow between observations,
with unchanged guards, is not detectable from incremental reads. Existing journals must
be replaced atomically when rewritten. No cursor is stored on disk.

The frozen legacy exporter is the semantic oracle. Cases include newline and provisional
EOF behavior, malformed rows, split UTF-8, universal line endings, rotation, restart,
helper lexical precedence, eviction, overlapping scrapes and explicit resource refusals.
The helper-label cache retains at most 4,096 records, checks no-follow regular-file
metadata on every reuse, and enumerates every directory on each scrape. Changed,
replaced, deleted and nonregular entries cannot reuse stale labels. Uncached reads
verify stable descriptor metadata before caching. This changes the helper read
cost, not the greatest-filename state selection or any journal contract.
The implementation retains aggregate state only, with bounded identities, labels, rows,
run count and rendered output. At a bound it refuses the scrape rather than publishing
partial metrics. Cache eviction must rebuild exact counters. Symlinks and nonregular
journal/helper inputs are not followed.

## Component design

Run on an isolated owned Linux host, with no executing guests. Pin baseline, candidate
and harness bytes by SHA-256 before the first timing. Six alternating AB/BA pairs per
case, fresh interpreter and fixture per arm. Use histories of approximately 1 MiB and
24 MiB per journal, distributed over either one or 32 retained runs, ten helper agent
records per run. The 24 MiB cases are primary; the smaller cases test scaling limits.

Measure the first full render separately. After warmup, retain eight unchanged and
eight append observations, appending ten records per run before each append poll.
Measure process and child CPU, wall time, `/proc/self/io` logical reads and peak RSS.
Hash rendered metrics after excluding the scrape-duration gauge. Require exact expected
counts and equal outputs across arms. Keep both input and source hashes. Fixture creation,
appending, output validation and process startup are outside measured calls. Use the real
Firecracker process census in both arms. Do not drop caches or alter shared host settings.

Acceptance uses the median paired candidate/baseline ratios with a deterministic paired
bootstrap interval. The upper 95% bound must satisfy the CPU/read reduction thresholds in
each primary idle and append case. Initial scans and small cases are reported separately.
The eight observations within a process are not eight independent host replicates.

## Native design

Use one source-pinned native kit for both arms, fresh runs, fixed agent count and workload,
and identical retained history. The treatment is the optional metrics stack enabled at its
normal five-second cadence; the control has its services stopped. Service state and scrape
success require readback. The visualization stays connected in both arms.

`swarm benchmark --metrics-probe` supplies 600 Echo actions per agent at 10 requests/s
for 60 seconds, with ten agents. It carries caller-local monotonic timings with microsecond
or better resolution. Default edge limits remain intact. Requests arrive at a declared
rate below the per-agent request ceiling; latency is measured from the scheduled arrival
to the validated response, so late wakeups are included. Report the offered load, achieved
throughput, exact action counts and response percentiles. This establishes interference at
that load, not the maximum capacity of the host. No model variability or model calls are
part of this workload. Guest output is advisory; root edge/Witness records, episode exit,
replay and cleanup must independently prove work and successful termination. After a
75-second boundary the command sends ten numbered timing chunks and one summary through
normal public world messages, two seconds apart, within the standard message rate. The
spec declares public channels, maxChars=1024 and messageBudget=20. Verification requires
all 600 samples per agent, no duplicate/missing chunks, exact 600 pings per agent, and no
timing-transport message before the last measured ping from any agent. The
[work auditor](metrics_native_audit.py) also requires transport request starts after
all ping edge response completions and conservative caller-completion bounds. Those
bounds use first edge arrival plus decoded local elapsed time plus a one-second margin.
A separately retained operator clock series must cover the run and keep the host
realtime-minus-monotonic offset range below 10 ms. The world lasts
120 seconds; the episode watchdog is 115 seconds. The same message transport runs in both
arms and is outside the measured interval.

Use six alternating on/off pairs. Require at least six successful periodic scrapes during
each on-arm's measured window and none in its off-arm. Report per-pair and aggregate p95,
throughput, failures, lateness, host CPU and RSS. Accept only when the upper paired 95%
latency ratio bound is at most 1.05 and the lower throughput ratio bound is at least 0.95.
Retain inconclusive and failed attempts; any design amendment precedes a new comparison.
Do not weaken security, accounting, replay or cleanup checks to improve a timing result.

## Operations and publication

Refresh both repositories before testing and before publication. Preserve concurrent main
changes and other agents' hosts. Follow OpenSwarm's authorized native deployment workflow
with an owned lease, bounded TTL, separate state, source-pinned kit and connected viewer.
This is a host-runtime regression test, not an lab game; lab worker hosts and
lab game control infrastructure are outside its scope. Keep evidence in `.runs/` and dated
findings in `notes/LOG.md`. Publish tested changes only after both component and native
acceptance. Verify owned provider resources, keys and SSH endpoint are absent at cleanup.

## Attribution follow-up

A failed native interference gate remains failed evidence. A new diagnostic must
identify missing timing information before choosing a new confirmation size or
changing the workload. The current one-second observer and scrape-success series
do not identify the exact exporter render interval, the remote viewer sender's
work interval, or a guest vCPU's runnable-but-unscheduled time.

The next preparation is an opt-in, bounded diagnostic path outside the production
exporter and default viewer behavior. Retain only monotonic start/end timestamps,
CPU deltas, operation kind and success, never metric bodies, request bodies,
credentials or arbitrary command lines. Separate exporter lock wait from rendering.
For the viewer, measure the on-host sender interval; a local SSH round-trip interval
alone includes network and client work and cannot establish host cost. Preserve
all existing sender allowlists and forced-command validation. Any instrumented
sender boundary requires independent review before a native run.

Buffer fixed-size numeric records in bounded memory, with an explicit overflow
failure and one post-window export. Avoid diagnostic file writes on the measured
request path. Verify observer CPU, allocated memory, dropped records and shutdown
ownership. Read scheduler counters only for independently identified owned VMM
threads; match process start identity so PID reuse cannot combine unrelated work.
Do not silently enable host-wide scheduler features or change CPU affinity, quotas,
niceness or collection cadence in this diagnostic.

First freeze instrumentation validity checks: exact outputs and failures with
profiling enabled/disabled, bounded records, no loss/duplication, timestamp ordering,
CPU/memory accounting and clean stop. Then predeclare a bounded A/A native pilot
with the same metrics state and instrumentation toggled in alternating order.
Retain the pilot's full latency distribution and uncertainty; a cheap component
probe alone does not establish negligible native instrumentation overhead.

Only after those results are reviewed, freeze one attribution comparison with
matched viewer behavior and exporter state changes. Its exact allocation, sample
count, source pins, instrumentation gate and stopping rules must exist before paid
execution. Keep the live viewer connected. Attribute timestamp coincidence as an
association, not a causal effect; guest scheduling, remote sender work and render
work may overlap. Any subsequent publication confirmation uses fresh evidence and
the original CPU/read and native-interference thresholds. An unmodified repeat
selected because it happened to pass is not qualification.

### Diagnostic implementation and pilot gates

The diagnostic [exporter wrapper](metrics_trace.py) pins the imported exporter,
separates lock wait from rendering and buffers at most 4,096 numeric intervals.
The disabled render hook is the original function. The HTTP lifecycle wrapper
itself changes request bookkeeping; compare the full instrumented service against
the original service in the native validity pilot. A terminal deadline remains a
failure even if a stop signal arrives during worker join. No interval export occurs
until HTTP admission has stopped and all request workers have joined. Bound the
exporter service's tasks and memory identically in both pilot arms; the production
thread-per-request HTTP server does not have an intrinsic admission limit.

The diagnostic [sender wrapper](sender_trace.py) accepts only the frozen read-only
rsync sender command for one owned run root. It retains the viewer's existing
operator SSH identity and client filters; it does not replace an SSH authorization
boundary. Binary/configuration hashes, boot identity and private collector paths
are required. A local socket admission/completion handshake accounts for at most
1,024 serial transfers. An interrupted transaction or overflow invalidates the
trace. Sender CPU comes from the owned child's wait accounting. Wall intervals
enclose spawn, sender work and exit polling, including scheduling delay; they are
not exact syscall timestamps and exclude SSH encryption. Whole-wrapper overhead,
including startup, binary hashing, polling and collector IPC, remains to be measured.

The [diagnostic viewer launcher](viewer_trace.py) preserves native filters and the
two-second copy-then-sleep cadence. It records bounded numeric attempts locally and
joins the mirror before export. The first failed transfer also retains at most
4 KiB of stderr, base64 encoded in the private receipt, with observed byte count,
EOF and truncation markers. Encoding is not redaction. Successful transfer output
is discarded. Nonblocking draining and a final bounded drain cannot wait on an
inherited pipe; late terminal observation still fails the transfer deadline.
Every nonzero exit remains fatal, including vanished-file exit 24. The normal sender command is the control; the
instrumented command is constructed only from an owned directory and digest.
Reconcile every local successful attempt with exactly one successful host interval.
The operator must stop/join the viewer and independently establish no local or host
sender remains before stopping the collector. A complete trace alone proves neither
successful HTTP responses nor correct transferred content. Exact output, HTTP
status, rsync exit status, manifest equality and count matching are separate gates.

The native viewer hides only `controller/evidence/controller-run.rc.tmp` on the
sender. The controller publishes its final return code by renaming that temporary
file. A sender-only hide avoids transferring the disappearing name while the
existing receiver include permits deletion of a stale cached copy. The local and
remote expected inventories apply the same exact exception. The final return-code
file and other temporary-looking records remain included; every nonzero transfer
still fails. A source-pinned local filter probe covers rename, required-file loss,
stale receiver cleanup and secret exclusion before another native confirmation.

The next native pilot compares identical metrics-enabled workloads with these
host diagnostics disabled and enabled. Use twelve pairs: odd pairs run disabled
then enabled; even pairs reverse that order. Keep the original ten guests, 600 pings per
guest, sixty-second offered-work window, fixture corpus, scrape cadence, connected
viewer and security/replay checks. The pending plan must bind current source and
image hashes, exact alternating allocation, sample count, service bounds, all
observer settings and cleanup ownership before infrastructure creation. A fresh
owned host has a maximum three-hour lease, with no new arm admitted in the final
fifteen minutes. Abort and preserve an incomplete allocation if the lease or an
evidence/correctness gate prevents completion; do not silently extend it. Compare
whole-system p95 and throughput with the original 1.05/0.95 confidence-bound gates;
report diagnostic CPU, memory, interval counts and every failure. No additional
pair may be added in response to the observed performance. An inconclusive pilot
does not establish non-interference and cannot qualify publication. Guest scheduler
sampling remains optional future work; these helpers do not enable host-wide
scheduler tracing or infer guest scheduling delay from sender/render overlap.

The [pilot operator](metrics_pilot_operator.py) admits only the declared allocation
on the owned lease. The [installer](metrics_pilot_install.py) binds pre-allocation
intent to installed sources, boot identity, history and kit; the
[Linux smoke check](metrics_pilot_smoke.py) exercises one real sender transfer,
HTTP render and observer start/exit/explicit-stop cycle before native admission.
The observer check uses the operator's actual arm/finish paths with a disposable
empty run. Retained successful exit status and independent stopped-state readback
are required; a missing unit cannot stand in for successful explicit cleanup.
Neither source tests nor this smoke establish
instrumentation overhead. The [remote controls](metrics_pilot_remote.py) retain
failed outcomes and available bounded diagnostics, including explicit missing-file
errors. Expiry prevents admission without disabling owned shutdown or readback.

For a newly frozen campaign, `operator_action: conduct` selects the supervised
`conduct` command. It performs setup, preparation, arming and owned viewer launch
without a conversation handoff, then waits for actual browser verification.
The older individual actions remain available for historical protocols.
The executor waits within the existing 120-second
preparation window for the `browser` action's actual UI observation and API checks.
That action publishes its complete receipt atomically. Receipt publication triggers
admission rechecks and execution without another operator command. Missing or late
browser evidence enters the ordinary recovery, close and diagnostic cleanup path.
Both the original wall-clock preparation guard and a monotonic deadline apply;
clock rollback cannot extend the wait. No conversation handoff belongs between
preparation and starting the waiter. Context checkpoints belong between accepted,
archived arms, never inside the browser verification window. An exclusive
execution admission marker prevents a second executor from recovering or closing
the first executor's run. SIGINT and SIGTERM enter bounded cleanup. The supervisor
retains viewer output, detects early child exit and reaps its direct child after
the existing mirror, sender-census and remote cleanup checks. A forced child stop
is failure, not proof that transfer descendants or remote resources are gone.
Conduct acceptance requires the retained clean child-exit receipt.
A failed allocation remains incomplete and
must not be resumed, even when the failure occurred before guest execution.

The [combined native gate](metrics_pilot_accept.py) requires exact workload/replay,
episode exit, clock coverage, the intended scrape target, joined diagnostics and
equal final mirrors. Its [interval checker](metrics_pilot_evidence.py) reconciles
attempts, completions and scrape/render timestamps. The
[pair analyzer](metrics_pilot_analyze.py) rechecks evidence hashes and requires
every allocated arm and cleanup receipt. It reports instrumentation qualification
only; it cannot qualify production publication.


## Revised exporter native confirmation

The helper-label cache candidate requires a separate native confirmation. The
[condition policy](metrics_campaign.py) distinguishes `exporter-confirmation`
from the historical `instrumentation` pilot. The fixed allocation contains
24 adjacent pairs, 48 runs. Odd pairs run metrics off then on; even pairs reverse
that order. Metrics off stops the exporter, Prometheus and node exporter, with
no listeners or sampled service processes. Metrics on runs the original exporter
command and requires successful five-second scrapes throughout the common work
window. Neither condition enables the host render or sender wrappers. The same
viewer, local bounded attempt recorder and one-second host observer remain in
both conditions. The exporter keeps the pilot's 192 MiB/64-task safety bounds
and restart-disabled policy, without CPU quota, affinity or niceness changes.

The original ten guests, 600 pings per guest, sixty-second fixed offered-load
window, 32-run/24 MiB fixture, runtime kit and replay checks remain unchanged.
This measures latency interference and completion at the declared offered load;
it does not establish saturation throughput. Existing component evidence is
separate from the native gate. A deterministic 10,000-sample paired bootstrap
with seed 20261022 requires median-ratio upper 95% latency at most 1.05 and lower
95% throughput at least 0.95. All 24 pairs and their cleanup receipts are required;
no extra pairs, replacement arms or changes based on interim performance are
permitted. Native qualification alone never sets `publication_qualified=true`.

One owned host has an immutable six-hour lease, with no new arm in its final
fifteen minutes. This allocation is a practical bounded confirmation, not a claim
of guaranteed statistical power. Previous elapsed arm times inform the budget;
results and timing rationale belong in the work log. Setup, source/intent review,
installation and frozen-plan review precede native execution. The
[local viewer preflight](metrics_pilot_install.py) runs as `preflight` after the
source/intent freeze and before preallocation review or any cloud allocation. It
stages the carried viewer through the real manifest-verifying workflow in a
fresh private temporary directory, checks the staged tap against the intent and
removes the temporary code. Installation and freeze require its intent-bound
receipt. The preallocation reviewer checks that receipt before provisioning;
the source check also runs `src/viewer/sync.py check --source` against the exact
donor commit. The existing host viewer suite exercises staging and HTTP serving,
including stale-manifest refusal. No viewer override replaces these checks.

The
[confirmation smoke](metrics_confirmation_smoke.py) exercises the actual arm,
observer-exit and explicit-stop paths in both conditions on temporary empty run
directories. It requires successful scrapes on and no metrics activity off.
Those directories are removed before admission. Smoke evidence is not native
performance evidence. The same live-browser handoff and independent cleanup
rules apply. Any correctness, lease or evidence refusal preserves an incomplete
allocation and prevents publication.
