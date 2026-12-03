# Lifecycle helper diagnostics

`sampling::prepare` constructs an optional self-sampler for
`daemon::run_with_sampling`. The normal `daemon::run` path is unchanged. No
installed service, registration field or CLI enables this API. It produces
bounded in-memory resource samples, not A14 records or lifecycle evidence.

The caller supplies the registered run, its own PID, trusted proc/cgroup roots,
verified clock-tick and page sizes, actual cgroup membership, cadence, attempt
and duration ceilings, activation timeout and a queue of one to four samples.
Preparation validates those inputs without reading kernel files or starting a
thread. The caller starts `Task::run` on an ordinary owned thread, retains its
handle independently of the daemon future, and observes its joined result
outside Tokio. Calling the task inside a Tokio runtime is refused.

The daemon activates the sampler after loading its registered configuration.
Activation checks run/PID binding and admits one activation. Rejection makes
diagnostics unavailable without changing the helper result. Return, error and
future cancellation request stop, including dropping an unpolled future. The
daemon guard has no worker handle and never joins. An unactivated task also has
a finite wait. Stop is monotone; the first stop cause is retained.

All Reader construction, clock checks and resource reads happen on that owned
thread. A read already in progress can outlast the sampling duration or stop
request. The owner must keep its handle while shutdown is pending and use an
external process deadline for a filesystem that never responds. Thread
cancellation does not provide a hard I/O bound. A returned stop signal is not
evidence of worker completion, final resource coverage or cgroup cleanup.

Each acquisition checks `/proc/PID/cgroup` before and after reading the process
and selected cgroup. The first successful PID birth, boot, process directory and
cgroup device/inode identities are retained; migration or replacement refuses
further acquisition. Missing whole targets stop sampling. Individual counter
errors remain typed alongside available fields. Process and cgroup totals overlap
and are not additive; cgroup limits remain leaf limits, not ancestor limits.
The helper's process/cgroup measurements include its sampler thread and queue
overhead. The thread has no independent RSS measurement.

Resource windows use Reader's identity-checked Linux `CLOCK_MONOTONIC`. There is
no private-clock fallback. `Instant` only schedules work. Unavailable time
namespace/boot identity makes optional sampling unavailable. Native composition
must provide the required identity visibility; restricted nonroot units can hide
the boot identity with `ProcSubset=pid`. This API does not loosen service policy.

Slow reads skip cadence slots instead of issuing catch-up bursts. Delivery never
waits for queue capacity. Samples retain attempt/tick numbers, Reader windows,
field errors and adjacent-acquisition CPU intervals. A rate's earlier endpoint
may have been dropped by a full queue; the rate is not a claim of complete raw
sample delivery. The final `Report` is returned through the owned task, outside
that queue. It separately counts acquisitions, whole-target failures, field
errors, missed ticks, full-queue drops and receiver closure. Counts are final
only after join; a process crash can lose them. `delivered` counts queue admission,
not downstream receipt or retention: dropping the receiver can discard accepted
samples. No terminal sample is promised.

Fixture tests use explicit private clocks and cannot establish Linux resource
coverage. The Linux acquisition test records either actual kernel-clock samples
or an explicit unavailable result. The handler test keeps a controlled Reader
blocked while the real Unix-socket STOP handler completes with a fake lifecycle.
Neither test establishes microVM isolation, native acceptance or overhead.
