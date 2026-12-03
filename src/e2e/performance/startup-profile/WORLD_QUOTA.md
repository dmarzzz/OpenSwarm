# World CPU quota diagnostic

Frozen 2026-10-19 on a Mac after the three-pair registration result.
Both arms select optimized native source `da4aff6`, published to main with its
evidence at `b74c392`. The original common snapshot is `250485437`. This uses
the existing final two-run allocation.

The instrumented pilot measured Hello.receive at 930.982 ms and engine construction at
1044.859 ms. Hypothesis: the registered 0.5-core world CPU quota delays guest
process startup and Python imports enough that raising it to 1.0 core reduces
Hello.receive by at least 30% in the matched follow-up. The preregistered test is
B <= 0.70 × A; using the pilot only as a scale reference predicts roughly 652 ms
or less for B. The actual fresh A trial, not the pilot, is the denominator. A
secondary prediction is at least 20% less engine construction time (about 836 ms
at the pilot scale). These thresholds are predictions, not general acceptance.

Run exactly one A then B pair, on two fresh dedicated DigitalOcean
g-16vcpu-64gb sfo2 hosts from the existing common snapshot. A uses CPU quota
50000/100000 and B uses 100000/100000. Both live and replay world roles change,
including their admitted VM cap and registered guest process quota. This adds
one core to the total admitted host charge. VM vCPUs, memory, agent quota and
cohort size remain the same. The common controller must derive admission from
the verified kit registration template before either arm runs.

Both arms use the same selected native implementation, binaries, guest images,
fixed ten-agent Echo spec, diagnostics and viewer procedure. The two kits were
symmetrically repacked before the common snapshot using the frozen utility;
manifest comparison permits only registration_template.world_limits.cpu_quota
to differ. Keep the original native binary source declaration. Pin both manifests,
packing receipts, controller/wrapper sources and parent before trial one. Each
fresh host reads both metadata sets back identically before measured setup; normal
controller verification checks selected artifact bytes. No cache drop, extra
warmup, new builder, new snapshot or guest-image build is introduced.

Report both absolute values and B/A change for Hello.receive, full engine
construction, Hello.begin, Setup, API-task-spawn timing, helper START/Ready spans,
first successful world requests, setup, execution and full direct workflow.
Do not sum nested or different-process clocks. Preserve CPU identity, boot IDs,
ordinary native/workload/replay/12-STOP audits, profile loss checks, and actual
root CPU readbacks for both world roles. Guest inner CPU quota remains registered
configuration rather than a new independent guest readback.

This pair uses the existing final two-run allocation: 600 nominal model calls,
720 under the workload retry bound, and no replacement trial. Inspect the viewer
before each workload. Retain and archive evidence before verified host deletion;
then delete the owned common snapshot. Both builders were already removed
with verified readbacks before this follow-up.
A missing audit, changed artifact, wrong quota or incomplete profile yields no
accepted timing comparison.

One pair can support or contradict this throttling hypothesis but cannot isolate
CPU scheduling from host variance, import I/O or connection delay. The pilot used
a builder and a separately retained world-profile supplement; it is context only.
A faster Hello does not establish a workload speedup, justify changing production
quotas, or complete RM-0005 performance acceptance. Report a missed prediction
without extending the allocation.
