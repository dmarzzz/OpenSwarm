# Resource counters

`openswarm-diagnostics` reads explicitly selected Linux processes, cgroups, host
counters and network interfaces. It uses `std` and the workspace's `libc` on
Linux. Acquisition has no worker or recursive discovery. A separate bounded
producer/writer prerequisite owns one blocking writer thread; there is no
installed service integration or A14 record format. The lifecycle helper's
[optional self-sampler](../openswarm-lifecycle/README.md) is a programmatic
consumer; native composition does not enable it yet.
The performance [inventory](../../../e2e/performance/contract/inventory.md) owns
the expected entities and their accounting boundaries.

`read::Reader::linux` takes trusted absolute roots for procfs, cgroup v2 and sysfs
`class/net`, plus `KernelUnits::from_verified(USER_HZ, PAGE_SIZE)`. The caller must
verify both values on the measured machine, for example with `getconf CLK_TCK`
and `getconf PAGESIZE`. There are no 100-Hz or 4-KiB defaults. The nanosecond
representation supports positive tick frequencies through one billion and
positive power-of-two page sizes; arithmetic overflow returns an error.

`Reader::fixture_roots` permits caller-owned Unix fixture trees on development
hosts. It establishes no Linux acquisition or performance evidence. The root
paths must belong to the intended machine and mount/network namespace. This
library is not a filesystem security boundary and must not read attacker-owned
directories. Operations are synchronous and byte/record bounded; they do not
promise a hard I/O deadline. Callers must isolate blocking work from request
paths and supervise stalled sampling separately.

## Counters and identity

| Source | Measurement and boundary |
| --- | --- |
| Process `stat` and `io` | User/system CPU ticks, virtual bytes, approximate RSS pages/bytes, thread count, character/syscall/disk-byte counts and cancelled writes. Child CPU is excluded. PID, start tick, proc-directory device/inode and boot identity must remain stable. |
| Cgroup `cpu.stat` | CPU microseconds and available throttling counters. Missing throttle fields remain `None`; partial field groups fail. |
| Cgroup `cpu.max` | Leaf quota and period only. `max` is known unlimited at that leaf. Ancestor limits still require separate inspection before reporting an effective quota. |
| `cpuset.cpus.effective` | Effective CPU identifiers exposed by this file; no inference from requested cpuset or quota. An empty set remains explicitly empty. |
| Cgroup memory | `memory.current`, `memory.peak` and `memory.stat`; anon/file byte fields are typed, and remaining named counters retain kernel-defined units. `memory.max` and `memory.high` retain this leaf's byte limits. Event counters are not summed as bytes. |
| Cgroup tasks | `pids.current` counts kernel tasks, including threads. `pids.max` retains this leaf's task limit; `ResourceLimit::Unlimited` means literal `max`, numeric zero remains zero, and missing files remain typed errors. |
| Cgroup pressure and I/O | CPU/memory/I/O PSI and per-device `io.stat`. PSI percentages and cumulative microseconds remain distinct. An absent `full` row remains unavailable. |
| Host | Aggregate `/proc/stat`, `/proc/meminfo`, and CPU/memory/I/O pressure. Historical `kB` memory units convert using 1,024 bytes. |
| Selected NIC | RX/TX bytes, ifindex, network namespace, sysfs directory identity and boot identity. Interface selection and attribution are caller-owned. Loopback and tunnels are not assumed external. |

Every sample brackets acquisition with identity checks. Process start time is
read before and after the other counters. Cgroup and interface directory handles
remain open during acquisition; path device/inode readback detects replacement.
Boot identity is checked again before returning. A missing entity or changed
identity fails the sample. An inaccessible, missing, malformed or oversized
optional counter file remains a typed error alongside the available fields.
There is no missing-to-zero fallback.

Successful file reads retain their own monotonic start/end window; the enclosing
sample window also covers identity reads, parsing and failed file attempts.
Failed fields retain their typed error and the enclosing sample window, not an
invented exact read time. `Reader::linux` and `Clock::linux_monotonic` use the
kernel's `CLOCK_MONOTONIC` nanoseconds without rebasing to a private `Instant` or
approximating from wall time. Independent Linux readers can compare windows
only when their observed boot ID and time-namespace device/inode agree.
Time namespaces can offset the clock even on the same boot. An open namespace
handle prevents inode reuse while a clock or its sample windows remain alive.
Each timestamp checks the calling thread's namespace before and after the clock
read; a mismatch fails acquisition. The selected proc root's boot must also
match the executing kernel. These checks require trusted `/proc`, Linux 5.6+
and CONFIG_TIME_NS; missing namespace identity fails, without a private-clock
fallback. System suspend is excluded from `CLOCK_MONOTONIC` elapsed time.
This constructor returns a typed error when diagnostic acquisition is
unavailable. Installed services do not enable sampling yet. Integration must retain
diagnostic unavailability without making ordinary service startup depend on
sampling; a performance gate can separately require that evidence.

`Clock::new`, `Clock::default` and `Reader::fixture_roots` explicitly retain
`ClockOrigin::PrivateInstant`. Only clones of the same private clock compare;
separate fixture readers and kernel/private mixtures are incompatible. The
public kernel domain is observed evidence, not an API for reconstructing a
trusted clock from arbitrary labels. No cross-host, guest/host, changed-boot or
unverified archived-record alignment is inferred. Clock identity reads add
synchronous filesystem work; this is a resource acquisition API, not the future
nonblocking request-probe writer. Nanoseconds describe units, not accuracy or
clock resolution. The Linux [time namespace](https://man7.org/linux/man-pages/man7/time_namespaces.7.html)
and [clock_gettime](https://man7.org/linux/man-pages/man3/clock_gettime.3.html)
contracts define these semantics.

## Interval calculations

`interval` checks identity, clock domain, ordering and counter regression before
deriving a rate. Overlapping or touching read windows cannot provide a positive
minimum elapsed duration and are refused. The estimate uses the difference of
read-window midpoints. The minimum/maximum elapsed durations and corresponding
rate bounds remain available, rather than treating a multi-file sample as atomic.

CPU cores used is CPU time divided by elapsed time. It is not a percent of a
quota, effective cpuset or physical host. Tick-derived results retain the source
quantum; window bounds do not include tick quantization. Host busy CPU uses user,
nice, system, IRQ and softirq time. Guest counters are already contained in
user/nice and are not added again. Idle, iowait and steal are excluded; Linux
documents that iowait can regress, so it is retained raw, not used in busy CPU.

Process/cgroup I/O rates use disk bytes, without subtracting cancelled writes or
substituting character counts. Process I/O includes waited-for children's I/O and
can jump when a child is reaped; parent and child process I/O is not additive.
A changed cgroup device set refuses an interval;
a newly seen device's previous counter is unknown. RX/TX use their respective
read windows. Memory values are gauges and are not converted to rates here.

No helper adds parent and child cgroups, guest and VMM totals, or independent
RSS values for threads, Tokio tasks or relays. Census, ancestor limits, entity
membership, terminal capture, sample cadence and missing-coverage policy remain
caller responsibilities. A14 producer/writer integration waits for joint schema
acceptance; this crate cannot make a run eligible.

## Bounds and verification

Each file is limited to 256 KiB and 4,096 lines. Maps admit at most 256 keys,
cgroup I/O at most 128 devices, and effective cpusets CPU ids below 65,536.
Counter overflow, duplicate keys/devices, invalid units and malformed fields
produce explicit errors. These are parser/acquisition bounds, not the campaign's
sampling or retention caps. One call reads one selected entity; callers must
bound the number and cadence of calls in the execution profile.

## Bounded producer/writer prerequisite

`producer::Writer::start` takes an already-open, exclusively owned `Write` sink,
explicit `Limits` and an explicit `Clock`. `Producer::reserve(kind, class, bytes)`
reserves record and byte capacity before payload construction. `commit` accepts
exactly that many bytes, checks bounded UTF-8 single-line framing and copies them
into an exact-sized buffer. Caller allocation capacity is never retained. The
convenience `offer` method is for records already encoded within their bound.
Neither method waits for queue capacity or storage, reads a clock, logs payloads,
or takes a writer-owned lock. The standard bounded channel is not claimed to be
lock-free or real-time.

Reservations, queued lines and the currently writing line all hold the same
capacity permits. Abandoning a reservation records one loss and releases both
permits. The queue admits at most 4,096 records and 4 MiB of payload, with a
4,096-byte maximum line. Data output is limited to 4,000,000 records and 256 MiB;
the separate control allowance is at most 32,768 records and 64 KiB. Callers
select smaller limits explicitly. Total output is bounded by the sum of both
allowances, including partial successful writes. A hit latches that class's cap;
later lines in that class are discarded and counted even if shorter. Control
capacity does not bypass its own byte/record caps. These are internal mechanical
limits, not fabricated A14 header fields or an admitted trial configuration.

The thread preserves accepted line bytes exactly. A partial write records the
bytes accepted so far and one failed record, closes admission and stops further
appends; queued records become `WriterStopped` losses. A flush error is distinct:
bytes already accepted by `Write` are not retroactively counted as unwritten.
There is one flush at successful drain and no fsync. The sink's own buffering,
file ownership, append mode, permissions and durable storage behavior belong to
its caller. Diagnostic success is never a durability claim.

Per-kind/per-reason loss counters are cumulative and never reset. Concurrent
snapshots can read cells at different instants; each cell is monotone, but only
a quiescent snapshot supports count reconciliation. Closing and active-offer
ownership share one atomic gate. Quiescence is checked before reading counters,
so a last concurrent refusal cannot turn an older snapshot into a final one.
Loss intervals remain unlocalized (`loss_from_ns: None`); no independently raced
minimum can create coverage. Counter overflow is explicit and makes exact
accounting unavailable. Snapshot clocks retain their actual origin and no time
is serialized; private fixture time never becomes host time. Offers entering
after close return `Closed` outside the segment's counters. Reservations already
admitted remain owned until committed or abandoned.
These counters are process memory, not durable evidence. A crash can lose the
remaining counts. The eventual file adapter must retain truncation/unknown loss
when its final control record is absent; a later segment cannot repair it.

`shutdown_until` closes admission and bounds the caller's wait for the worker.
Timeout returns `PendingShutdown`, retaining its join handle and all outstanding
ownership. It does not cancel a blocked `Write`. Waiting again can join after
the sink resumes. **Dropping either owner requests close and joins without a
deadline.** Owner teardown must run outside request paths and async executor
threads, under a process/deadline owner that can stop a stuck process. Safe
placement and shutdown wiring are required service-adapter gates; documentation
alone does not establish them. Producers never join. If a writer fails with a
caller still holding a reservation, the joined report remains non-quiescent
until that reservation is released; no clean completion is implied.
Outstanding reservations must be committed or dropped before blocking owner
teardown; that owner cannot cancel a reservation still held by its caller.

This unit validates framing and mechanics only. It does not validate JSON keys,
redaction, A14 payloads, sequence numbers, clock alignment, header/drop/close
records, restart segments or drop coalescing. The H0-gated serializer must own
numbering on dequeue and final control records, apply semantic validation, and
preserve these capacity bounds. Native hooks and complete PF-02 coverage remain
separate work. Tests use stalled, partial, failed and panicking sinks, concurrent
refusals/snapshots, abandonment, close races and actual local file readback.

Run from `src/rust/` with the isolated environment in
[RUST_STANDARDS](../../../docs/RUST_STANDARDS.md):

```sh
cargo test --locked -p openswarm-diagnostics
cargo clippy --locked -p openswarm-diagnostics --all-targets -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo doc --locked -p openswarm-diagnostics --no-deps
cargo +nightly-2026-04-16 fmt -p openswarm-diagnostics -- --check
```

Fixtures cover proc names containing spaces/parentheses/newlines and non-UTF-8
bytes (the name is opaque, numeric fields stay strict), nondefault
units, missing controllers, partial/error reads, counter resets, PID/cgroup/NIC
incarnations, window overlap and integer bounds. Deterministic byte mutations
exercise each parser without adding a runtime dependency. A Linux-only smoke test
reads the current process, host CPU/memory, cgroup v2 root CPU and selected loopback interface using
units from `getconf`; its prerequisites fail the test instead of silently skipping.
Additional Linux tests compare independent readers and a child process against
the parent's kernel-clock bracket. The ignored child entry point is invoked by
the parent test. Wrong proc boot, namespace mismatch, private/kernel mixing and
timespec conversion overflow reject. On macOS the Linux tests are not compiled;
executed acquisition tests use fixtures and Linux clock construction refuses.
The private syscall module also has an ignored raw-clock probe for independent
process bracketing on kernels without time namespaces. That probe establishes
only the syscall's origin; it does not establish identity-bound Reader operation
or satisfy the namespace prerequisite.

The following fixtures reproduce examples from the Linux kernel documentation,
retrieved 2026-10-16. They are documented format examples, not measurements of an
OpenSwarm host:

- `tests/fixtures/proc-stat.txt`: [procfs aggregate CPU example](https://docs.kernel.org/filesystems/proc.html#miscellaneous-kernel-statistics-in-proc-stat).
- `tests/fixtures/io.stat`: [cgroup v2 I/O example](https://docs.kernel.org/admin-guide/cgroup-v2.html#io-interface-files).
- `tests/fixtures/pressure.txt`: [PSI interface example](https://docs.kernel.org/accounting/psi.html#pressure-interface).

Other fixture values are explicitly constructed for exact assertions. The
[procfs documentation](https://docs.kernel.org/filesystems/proc.html) also owns the
process field positions, RSS approximation and memory-unit behavior.
