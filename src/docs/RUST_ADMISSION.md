# M5 capacity admission and readback planner

Slice C8 of the [Rust migration](RUST_MIGRATION.md) ports the capacity,
PIT-attribution and readback decisions of
[M5: resource admission, recovery and snapshots](RUST_MIGRATION.md#m5-resource-admission-recovery-and-snapshots)
into one pure crate, `openswarm-admission`. The crate decides; it never reads
`/proc`, never runs as root, never spawns a process and never moves a task. The
M3 lifecycle helper and the Firecracker provider feed it facts and consume its
plan through the serializable seam in section 2. This document is the
interface outline and decision record; the code under
`src/rust/crates/openswarm-admission/` implements it and its tests are the
evidence.

Legacy reference: `src/openswarm/capacity.py` ([CAPACITY.md](legacy/CAPACITY.md)),
`sandbox/timer_primitives.py`, `sandbox/timer_accounting.py`
([KVM_TIMER_ACCOUNTING.md](legacy/KVM_TIMER_ACCOUNTING.md)), `sandbox/firecracker.py`
(`_verify_host_process`, teardown receipts) and `sandbox/host_assessment.py`.
Donor numbers: `src/rust/crates/openswarm-sandbox/src/firecracker.rs`
(`cpu.max = vcpus × 100000 100000`, `memory.max = guest + 128 MiB`,
`pids.max = 64`, `smt: false`, 1..=32 vCPUs, ≥ 128 MiB guest memory, a 1 MiB
console cap, guest scratch in tmpfs) and [SANDBOXES.md](../rust/docs/SANDBOXES.md)
(start and stop read-backs). The donor hard-links the root drive into the jail;
the M3 helper stages it by copy or reflink instead, and the planner charges it
accordingly (rule 6).

## 1. Interface outline

```text
plan(host: &HostProfile, policy: &Policy, manifest: &WorkloadManifest,
     services: &ServiceHeadroom, kernel: &KernelHeadroom)
    -> Result<AdmittedPlan, AdmissionError>
```

Every input is a typed struct; every refusal is a typed `AdmissionError`
variant with a stable `Display`. There are no defaults: a `HostProfile` is
built from `HostFacts` (one `Option` per fact) by `HostProfile::from_facts`,
which refuses with `MissingFact { fact }` for any `None`. Nothing in the
planner reads a clock, a file or an environment variable. The planner takes
*effective* facts and typed enforcement mechanisms; it does not probe. An
enforcement it does not know is `UnsupportedEnforcement`, never a guess.

### Inputs

| Input | Fields | Source |
| --- | --- | --- |
| `HostProfile` | `physical_cores`, `smt`, `topology` (`GuestVisible` or `HostAttested`); `online_cpus`; `cpuset_effective_cpus` (the guests' parent cgroup); `ancestors` (every cgroup from the root's child down to the parent, each with `cpu.max` as `{quota, period}`, `memory.max`, `pids.max`); `sibling_cpu_reservations` (`{cgroup, cpu}`: CPU already promised to cgroups beside the parent that are not in this manifest); `mem_total_bytes`; `run_root_free_bytes`; `nr_open`; `file_max`; `pid_max`; `threads_max`; `tasks_in_use`; `kernel_release`; `mitigation` | `/proc/cpuinfo`, `/sys/devices/system/cpu/{smt/control,online}`, the parent's `cpuset.cpus.effective`, each ancestor's limit files, `statvfs` of the run root, `/proc/sys/fs/{nr_open,file-max}`, `/proc/sys/kernel/{pid_max,threads-max,osrelease}`, `/proc/loadavg` (the task count), `/sys/devices/system/cpu/vulnerabilities/*`, the operator's attestation record |
| `Policy` | `reviewed_kernel_releases`: the kernels the PIT accounting argument was reviewed on. `6.8.0-142-generic` is the pin for the worker it was reviewed on, not a support claim for that version elsewhere | the run's pinned profile |
| `WorkloadManifest` | `agents`, `agent_recipe`, `live_world_guests`, `replay_world_guests`, `world_recipe`, optional `agent_templated` (default false, omitted when false) | the run spec |
| `GuestRecipe` | `vcpus`; `cpu: {quota_us, period_us}`; `guest_memory_bytes` (a whole number of MiB); `vmm_overhead_bytes`; `pids`; `nofile`; `fd_topology`; `disk: {root_drive, scratch, host_files}` | the root-frozen recipe (section 2) |
| `ServiceHeadroom` | the six nonroot roles `edge`, `world`, `gateway`, `witness`, `coordinator`, `observer` and the root `helper`: each a `Reservation { cgroup, cpu, memory_bytes, pids, nofile, fd_topology, disk }` in its own cgroup, charged exactly once. Every real host process of a run is in one of these; the coordinator is `openswarm run`, no longer in the kernel reserve. The coordinator and observer values in the worked example are placeholders for root to set | the deployment profile |
| `KernelHeadroom` | `cpu`, `memory_bytes`, `pids`, `fds`, `disk_bytes`: a reserve for the kernel and unrelated host work. It is the one unenforced input, the plan labels it a reserve, and no OpenSwarm process is accounted in it | the deployment profile |

`HostProfile::from_proc(&ProcSources)` (module `proc`) builds `HostFacts` from
*provided text* for each of those files, then calls `from_facts`. A missing
text is a missing fact; a malformed text is `InconsistentFact`. Tests feed
strings; nothing reads the live `/proc`.

### Outputs

`AdmittedPlan` carries, for the helper to consume verbatim:

- `agent_limits` and `world_limits`: `CgroupLimits` (section 2). `cpu_max_line()` renders the exact `cpu.max` text. The helper writes these; it does not derive its own.
- `counts`: agents, live world guests, replay world guests.
- `totals` and `budgets`: the five sums (`cpu` as an exact rational, `memory_bytes`, `pids`, `fds`, `disk_bytes`) and the five effective caps they were checked against, so a receipt shows the arithmetic.
- `mitigation`: `MitigationOutcome::Development { security_acceptance: false, physical_topology, blockers, unverified }` or `MitigationOutcome::Production { security_acceptance: true, physical_topology, verified }` (section 4).
- `attribution`: `AttributionScope` stating what the plan bounds and what it does not (section 8).
- `kernel_release`: the reviewed pin the plan is for.

`AdmissionError` is the only refusal type. Its variants: `MissingFact`,
`InconsistentFact`, `Overflow`, `InvalidRecipe`, `UnsupportedEnforcement`,
`CapExceeded { cap, required, available }`, `EmptyWorkload`,
`WorldGuestsUnpaired`, `KernelNotReviewed`, `SmtEnabledInProduction`,
`TopologyNotAttested`, `ProductionMitigationUnverified`, `PitAmbiguous`,
`PitMissing`, `PitNotRootKernelTask`, `ReadbackMismatch`, `ReadbackIncomplete`,
`StopResidue`. Callers match on the variant, never on the string.

## 2. The serializable seam

The root-frozen recipe carries a `GuestRecipe`; the launcher consumes the
`CgroupLimits` the plan fixes for it and validates the start readback against
its `expected_readback`. Both serialize with serde: field names are the Rust
names, enum variants are `snake_case`, and the test
`the_serializable_seam_has_the_documented_names` pins them.

`GuestRecipe`: `vcpus`, `cpu {quota_us, period_us}`, `guest_memory_bytes`,
`vmm_overhead_bytes`, `pids`, `nofile`,
`fd_topology` (`"pids_times_nofile"` or
`{"processes": {"count", "bound"}}` with `bound` one of
`"seccomp_filter_denies_process_creation"`, `"tasks_max"`),
`disk {root_drive, scratch, host_files[{name, cap_bytes}]}` with `root_drive`
one of `{"shared_read_only": {"image_bytes"}}`, `{"read_only_copy": {"image_bytes"}}`,
`{"read_only_reflink": {"image_bytes"}}`,
`"writable"` and `scratch` one of `"guest_tmpfs_bounded_by_vm"`,
`{"host_file": {"bytes"}}`, `"unenforced"`.

`CgroupLimits`, in order: `cpu_max {quota_us, period_us}`, `memory_max_bytes`,
`memory_swap_max_bytes` (0), `memory_oom_group` (true), `pids_max`, `nofile`,
`fd_topology`, `fd_aggregate`, `disk`, `host_disk_bytes`,
`vmm {vcpus, guest_memory_bytes, smt}`, and
`expected_readback {controllers, cpu_max, memory_max, memory_swap_max,
memory_oom_group, pids_max, nofile, seccomp_filter_required, vcpu_count,
mem_size_mib, smt}`: the limit files rendered exactly as the kernel will show
them, the VMM's `RLIMIT_NOFILE`, whether a seccomp filter must be present,
and the `machine-config` values. The launcher writes what `CgroupLimits` says
and reads back what `expected_readback` says; it never derives either from
"donor memory + 128 MiB" or "CPU = vCPUs".

## 3. Capacity rules

1. **Hard caps, not idle RSS.** The planner has no `MemAvailable`, RSS or
   `memory.current` input. Each guest costs exactly its cgroup `memory.max`
   (`guest_memory_bytes + vmm_overhead_bytes`); each service costs its
   reservation; the kernel costs its headroom. The legacy "subtract tracked
   anonymous memory from MemAvailable" check is not ported: a busy guest fills
   its cap, so the cap is the only bound worth summing. A helper may still
   refuse at start on a live `MemAvailable` shortfall; that is a readiness
   check, not capacity.
2. **CPU is a rational rate, compared exactly.** A `CpuRate` is
   `quota_us / period_us`; the planner never adds raw `quota_us` values
   because an ancestor's `cpu.max` may use a period other than 100 000. Sums
   and comparisons use reduced `u128` rationals with checked arithmetic
   (`Ratio`). The **effective CPU cap** is the minimum of `online_cpus`, the
   parent's `cpuset.cpus.effective` count and every ancestor's `cpu.max`
   rate, minus the sibling reservations; a negative result is
   `InconsistentFact`.
3. **The quota is the CPU cap; the vCPU count is not.** A guest's CPU cost is
   its `cpu` rate, the value the helper writes to `cpu.max`. A recipe with
   4 vCPUs and `50000/100000` costs half a CPU; fifty of them fit on a 32-CPU
   host even though 200 vCPUs do not. The planner refuses a rate above
   `vcpus` (`InvalidRecipe`: a guest cannot run more than its vCPUs) and never
   substitutes `vcpus` for the quota.
4. **Memory and PIDs are the minimum over ancestors.**
   `memory ≤ min(MemTotal, every ancestor memory.max)`;
   `pids ≤ min(pid_max, threads-max, every ancestor pids.max) − tasks_in_use`.
   `pid_max` is a namespace range, not remaining capacity, so the in-use task
   count is subtracted and `threads-max` (the kernel's real task ceiling) is
   included.
5. **File descriptors are per process, not per cgroup.** `RLIMIT_NOFILE`
   bounds one fd table; a cgroup with `pids.max = N` and `nofile = F` can hold
   up to `N × F` descriptors. Each reservation declares an `FdTopology`:
   `PidsTimesNofile` (the conservative bound) or
   `Processes { count, bound }` (an explicit, checkable constraint:
   `1 ≤ count ≤ pids`, `bound` a typed `ProcessBound`). The aggregate is
   charged against `file-max`; every `nofile` must be `≤ nr_open`. A
   Firecracker jail is one process whose seccomp filter denies `fork`,
   process `clone` and `execve`, so a guest recipe may declare
   `Processes { count: 1, bound: SeccompFilterDeniesProcessCreation }`; the
   readback then requires `Seccomp: 2` on the VMM (section 6). Nothing implies
   an aggregate cap the kernel does not enforce.
6. **Disk is an enforcement mechanism, not a number.** A `GuestDisk` names the
   root drive (`SharedReadOnly { image_bytes }`: a read-only bind mount of the
   one sealed copy the helper hashed, charged nothing per guest; or
   `ReadOnlyCopy { image_bytes }` / `ReadOnlyReflink { image_bytes }`: staged by
   copy or reflink, never by hard link, and charged the whole image per guest
   because reflink sharing is not verified before start), the scratch
   (`GuestTmpfsBoundedByVm`: guest memory, charged nothing on the host, or
   `HostFile { bytes }`) and every host-side bounded file (`console` 1 MiB,
   `facts`, `output`, each with its cap). A service's `DiskEnforcement` is a
   `ProjectQuota`, a `FixedSizeVolume` or `BoundedFiles`. The charged
   `host_disk_bytes` is derived from those mechanisms; `Writable` roots,
   `Unenforced` scratch or `Unenforced` service disk are
   `UnsupportedEnforcement`. The kernel headroom's `disk_bytes` is a reserve
   and is labelled so. The jail base must be on the run root's filesystem, or
   the helper supplies the smaller free space.
7. **Checked arithmetic.** Every multiply, add and subtract is `checked_*`; an
   overflow is `Overflow { quantity }`, never a wrap and never a saturate
   (`cpus(n)` returns `None` when a count does not fit).
8. **Every fact required.** Any `None` in `HostFacts` is `MissingFact`; a
   malformed or self-contradicting fact (`online_cpus < physical_cores`,
   `MemTotal = 0`, `cpuset_effective_cpus > online_cpus`, `tasks_in_use` above
   the task ceiling, a non-absolute cgroup path) is `InconsistentFact`. With
   `topology = HostAttested`, `smt = Enabled` with
   `online_cpus == physical_cores` (or off with more CPUs than cores) is
   `InconsistentFact` too; with `GuestVisible` the pair is recorded, not
   judged (section 4).
9. **Each service cgroup is charged exactly once.** Two services naming one
   `cgroup` is `InvalidRecipe { DuplicateCgroupPath }`; a sibling reservation
   naming a service's cgroup is `InconsistentFact` (it would be charged
   twice).
10. **World guests come in pairs.** `live_world_guests == replay_world_guests`
    (each live world has a fresh, independent replay guest), otherwise
    `WorldGuestsUnpaired`. Zero of both is the built-in world path.
11. **Recipe bounds follow the provider.** 1..=32 vCPUs, `quota_us ≥ 1000`
    (the kernel's minimum) and `period_us` in `1000..=1000000`, guest memory
    ≥ 128 MiB and a whole number of MiB (`mem_size_mib` is exact, never
    floored), nonzero VMM overhead (a zero overhead is an unknown, not a
    measurement), `pids ≥ vcpus + 2`, `nofile ≥ 1`.
12. **Warm (C11) charges are explicit.** With `agent_templated: true` every
    agent guest's `host_files` gain `snapshot_memory` (guest memory) and
    `snapshot_state` (16 MiB); `template_store` (guest memory + 16 MiB) is
    listed in the agent limits and charged once per run, not per guest. World
    recipes are never templated. Naming any of the three files by hand is
    `InvalidRecipe { WarmFileDeclared }`. Without the flag the manifest and the
    plan serialize byte-identically to before the field existed.

### Worked example: 32 vCPU / 128 GiB admits 50 agents + 2 world guests

Host: 16 physical cores, SMT enabled, 32 online CPUs, parent cpuset 32 CPUs,
one ancestor (`/firecracker`) with `cpu.max = max 100000`, `memory.max = max`,
`pids.max = max`, no sibling reservations, topology `GuestVisible`, `MemTotal`
137 438 953 472 B (128 GiB), 200 GiB free at the run root, `nr_open` 1 048 576,
`file-max` 8 388 608, `pid_max` 4 194 304, `threads-max` 1 031 486,
`tasks_in_use` 1 200, kernel `6.8.0-142-generic` (this worker's reviewed pin),
mode `Development`.

Root's initial native recipes (explicit initial values to measure against, not
runtime defaults; no automatic cap relaxation). Inside the agent guest the
1024 MiB is a 512 MiB episode cap, explicitly capped tmpfs and output
allowances and 128 MiB init/runner headroom; inside the world guest the 512 MiB
is a 256 MiB episode cap, a small tmpfs and 128 MiB headroom. The VMM overhead
is 256 MiB, deliberately above the donor's 128 MiB, until the helper measures
it. The planner sees the guest size and the VMM overhead and writes their sum
as `memory.max`: 1 280 MiB per agent, 768 MiB per world guest (approved as the
initial finite recipe; readback still required). The root image is charged at
64 MiB per guest, the initial image size.

| Recipe or reservation | CPU rate | `memory.max` | pids | nofile × fd topology | host disk |
| --- | ---: | ---: | ---: | ---: | ---: |
| Agent guest (×50): 1 vCPU, 1024 MiB guest, 256 MiB VMM | 50000/100000 = 0.5 | 1 280 MiB | 64 | 256 × 1 process (seccomp) = 256 | image copy 64 + console 1 + facts 1 + output 64 = 130 MiB |
| World guest (×2, live + replay): 1 vCPU, 512 MiB guest, 256 MiB VMM | 0.5 | 768 MiB | 64 | 256 × 1 = 256 | 64 + 1 + 1 + 256 = 322 MiB |
| edge | 1 | 1 GiB | 128 | 4 096 × 128 = 524 288 | bounded files 256 MiB |
| world server | 1 | 1 GiB | 128 | 1 024 × 128 = 131 072 | bounded files 256 MiB |
| gateway | 1 | 1 GiB | 128 | 4 096 × 128 = 524 288 | bounded files 256 MiB |
| witness | 0.5 | 1 GiB | 64 | 1 024 × 64 = 65 536 | project quota 4 GiB |
| coordinator (`openswarm run`), placeholder for root to set | 0.5 | 512 MiB | 64 | 1 024 × 64 = 65 536 | bounded files 64 MiB |
| observer, placeholder for root to set | 0.5 | 512 MiB | 64 | 1 024 × 64 = 65 536 | bounded files 256 MiB |
| helper (root) | 0.5 | 512 MiB | 256 | 8 192 × 256 = 2 097 152 | bounded files 64 MiB |
| kernel headroom (reserve) | 1 | 4 GiB | 1 024 | 65 536 | 1 GiB |

The seven service cgroups are 5 CPUs and the kernel reserve 1: 6 CPUs that are not guests.
With the two world guests (1 CPU) the cost that does not scale with the agent
count is 7 CPUs, 11 264 MiB, 1 984 pids, 3 539 456 fds and 6 916 MiB of disk.

Totals against effective budgets:

| Budget | Required | Available | Fits |
| --- | ---: | ---: | --- |
| CPU (rational) | 50×½ + 2×½ + 5 + 1 = **32** | min(32 online, 32 cpuset, ancestor max) − 0 = **32** | yes, exactly at the cap |
| Memory | 50×1 280 + 2×768 + 5 632 + 4 096 MiB = **75 264 MiB** (78 920 024 064 B) | min(131 072 MiB, max) = **131 072 MiB** | yes |
| PIDs | 3 200 + 128 + 832 + 1 024 = **5 184** | min(4 194 304, 1 031 486, max) − 1 200 = **1 030 286** | yes |
| FDs | 12 800 + 512 + 3 473 408 + 65 536 = **3 552 256** | **8 388 608** | yes |
| Disk | 50×130 + 2×322 + 5 248 + 1 024 MiB = **13 416 MiB** | **204 800 MiB** | yes |

Admitted plan: `agent_limits = {cpu.max "50000 100000", memory.max 1342177280, memory.swap.max 0, memory.oom.group 1, pids.max 64, nofile 256, host_disk_bytes 136314880, vmm {1 vCPU, 1073741824 B, smt false}, expected_readback {…, nofile 256, seccomp_filter_required true}}`,
`world_limits = {cpu.max "50000 100000", memory.max 805306368, …, pids.max 64, nofile 256, host_disk_bytes 337641472, vmm {1 vCPU, 536870912 B, smt false}}`,
`mitigation = Development { security_acceptance: false, physical_topology: Unknown, blockers: [the vulnerability texts that are not clean], unverified: [guest-visible topology, SMT siblings, physical microcode/firmware, physical SMT and memory hardware, complete Firecracker production-host recommendations] }`.

The boundaries are derived from the facts, not asserted by fiat. The first
agent count that crosses each cap on this host is:

| Cap | First crossing count | Arithmetic |
| --- | ---: | --- |
| CPU | **51** | 7 + 51 × ½ = 32.5 > 32; 50 agents sit exactly at the cap |
| Memory | 94 | 11 264 + 94 × 1 280 = 131 584 > 131 072 MiB |
| PIDs | 16 068 | 1 984 + 16 068 × 64 > 1 030 286 |
| FDs | 18 943 | 3 539 456 + 18 943 × 256 > 8 388 608; 18 942 sits exactly at the cap |
| Disk | 1 523 | 6 916 + 1 523 × 130 = 204 906 > 204 800 MiB |

So the binding cap is CPU: 50 + 2 (the minimum campaign) is admitted at
`32/32`, and 51 + 2 is `CapExceeded { cap: Cpu, required: "65/2", available: "32" }`.
At 50 agents the memory cap admits an agent `memory.max` up to
⌊(131 072 − 11 264) MiB / 50⌋ = 2 512 555 868 B (2 396.16 MiB); a 1 536 MiB
VMM cap therefore still fits (88 064 MiB in all), that exact value fits, and
one byte more is `CapExceeded { cap: Memory, … }`. The tests compute every one
of these crossings independently from the recipe fields and assert admission
one below and refusal exactly at the crossing, with the cap named; per cap, a
host whose budget is shrunk so that cap binds is checked the same way.

Other refusals on the same host:

- The ancestor at `cpu.max = 1500000 50000` (30 CPUs with a 50 ms period):
  the effective cap is 30, so 50 + 2 (32 CPUs) is refused on CPU. Raw quota
  arithmetic would have read 1 500 000 as fifteen CPUs; rational comparison
  reads it as thirty. At `1600000 50000` the cap is 32 and it fits.
- A sibling reservation of 1.5 CPUs in `/system.slice` lowers the cap to
  30.5 and refuses; a sibling reservation naming `/openswarm-services/edge`
  is refused as a double charge.
- The same workload on a 32-core, SMT-disabled host in `Production` mode with
  `HostAttested` topology, every vulnerability text `Not affected` or
  `Mitigation:` and the four physical attestations recorded admits with
  `MitigationOutcome::Production`. With SMT enabled it is
  `SmtEnabledInProduction`; with guest-visible topology it is
  `TopologyNotAttested`; with `mmio_stale_data` vulnerable or one attestation
  missing it is `ProductionMitigationUnverified { blockers }`.

The property tests generate thousands of random hosts, recipes and headrooms
with a seeded generator and assert that every admitted plan's totals are at or
under every budget, that per-recipe limits equal the recipe and the expected
readback is their rendering, and that the same inputs always yield the same
refusal.

## 4. Profiles: development versus production

The outcome is explicit on every plan, and the two profiles are split.

- `Development`: admitted with `security_acceptance: false`. The plan lists
  every kernel vulnerability text that is not `Not affected`, `Mitigation:`
  or `KVM: Mitigation:` as a blocker (honest kernel evidence, never relabelled)
  and always lists what a kernel cannot attest as unverified: physical
  microcode and firmware, physical SMT and memory hardware, the complete
  Firecracker production-host recommendations. With `topology = GuestVisible`
  the plan says `physical_topology: Unknown`: the core count and SMT state
  are what the hypervisor shows a guest, and virtual CPUs showing one thread
  per core are never relabelled "SMT verified off". SMT may be enabled; the
  budget counts online CPUs because `cpu.max` is denominated in logical-CPU
  time, and the plan says SMT siblings are not full cores.
- `Production`: admitted with `security_acceptance: true` only if the
  vulnerability map is non-empty and every text is clean (an
  `mmio_stale_data` vulnerability refuses by name), SMT is `Disabled` or
  `NotSupported`, `topology` is `HostAttested` (an unknown physical topology
  refuses), and all four physical attestations (`Microcode`, `Firmware`,
  `SmtDisabled`, `MemoryHardware`) are present in the operator's record. The
  planner cannot verify those attestations itself and says so; it refuses
  their absence. This matches `host_assessment.py`: sysfs strings never make
  production verified. The `online_cpus`/`physical_cores`/`smt`
  self-consistency check applies to attested topology only, where it is a
  claim; production strictness comes from `HostAttested`.

## 5. PIT attribution

`attribute_pit(before: &BTreeSet<KernelTask>, after: &BTreeSet<KernelTask>)
-> Result<PitPlacement, AdmissionError>` ports `_unique_new` and the
root-cgroup check. A `KernelTask` is `(pid, start_time, name, cgroup,
kernel_thread)`; identity is pid plus start time, so a reused pid is a
different task. Exactly one new task must appear, it must be a kernel thread
named `kvm-pit/…` in the root cgroup (`0::/`). Otherwise:

- zero candidates (unidentifiable) → `PitMissing`;
- two or more → `PitAmbiguous { candidates }`, and because the only value that
  can instruct a move is a returned `PitPlacement`, no task is moved on that
  path (there is nothing to move with);
- the one candidate is not a root-cgroup kernel thread → `PitNotRootKernelTask { pid }`.

The planner also refuses `KernelNotReviewed` when `kernel_release` is not in
`Policy::reviewed_kernel_releases`: the lifetime argument in
KVM_TIMER_ACCOUNTING.md was verified on `6.8.0-142-generic` on one worker;
the pin is that worker's, not a general support claim.

## 6. Readback contract

After start the helper reads back and the planner validates with
`validate_start_readback(plan, role, jail_cgroup, expected_pit, &StartReadback)`,
where `jail_cgroup` is the exact `/proc/<pid>/cgroup` line the launcher expects
(`0::/firecracker/<jail id>`) and `expected_pit` is the `KernelTask` that
`attribute_pit` identified (`None` when the profile places no PIT helper). The
helper moves that task into the jail under the shared
`/run/openswarm-kvm-pit.lock`, pinning the KVM VM file with `pidfd_getfd` for
the duration of the write and closing the pin before `Started`; the planner
only needs the typed shape it reads back (`StartReadback.pit: Option<{pid,
start_time, cgroup}>`):

| Read back | Must equal |
| --- | --- |
| `cgroup.controllers` of the jail cgroup | contains `cpu`, `memory`, `pids` |
| `cpu.max`, `memory.max`, `memory.swap.max`, `memory.oom.group`, `pids.max` texts | `expected_readback` (`"50000 100000"`, `"1342177280"`, `"0"`, `"1"`, `"64"`) |
| the VMM's `/proc/<pid>/cgroup` | exactly `jail_cgroup`, which is below the root |
| `cgroup.procs` | exactly `{vmm pid, pit pid}` when a PIT was identified, exactly `{vmm pid}` otherwise; any other pid refuses |
| the identified PIT helper (`pit`) | present iff `expected_pit` is; its `pid` and `/proc/<pid>/stat` `starttime` equal the identified task's (a reused pid with another `starttime` refuses); its `/proc/<pid>/cgroup` is exactly `jail_cgroup` |
| `vm.json` `machine-config` | `vcpu_count`, `mem_size_mib`, `smt = false` |
| `Max open files` (hard) in `/proc/<pid>/limits` | `expected_readback.nofile` |
| `Seccomp:` in every `/proc/<pid>/task/*/status` (the weakest reported) | `2` (a filter) when `seccomp_filter_required`, which is what justifies `Processes { count: 1 }` |

Any difference is `ReadbackMismatch { field, expected, actual }`; a field the
helper could not read is `ReadbackIncomplete { field }`. Both refuse. The
check takes only the plan, so it is identical in the development and
production profiles: a native Firecracker launch whose primitives are absent
(no cgroup v2 controller, an unwritable or missing `cpu.max`, no
`/proc/<pid>/limits`) fails closed in both.

After stop, `validate_stop_readback(&StopReadback)` requires each of the VMM
process, processes of the jail uid, the cgroup directory, the jail directory,
the network namespace, the uid claim and the PIT helper to be observed
`Absent`. `Present` is `StopResidue { residue }`; `Unknown` is
`ReadbackIncomplete`. The planner never counts a cleanup as proven from a
missing observation.

## 7. Enforcement distinctions (root's review)

| Resource | Enforced by | What the planner compares |
| --- | --- | --- |
| CPU | `cpu.max` on the jail, every ancestor's `cpu.max`, the parent's cpuset, online CPUs | exact rationals; the minimum of all ceilings minus sibling reservations |
| Memory | `memory.max` + `memory.swap.max 0` + `memory.oom.group 1` on the jail and ancestors | `u64` bytes against the minimum ceiling |
| PIDs | `pids.max` on the jail and ancestors; the kernel's `threads-max` | available headroom, not the `pid_max` range |
| FDs | `RLIMIT_NOFILE` per fd table only, read back from `/proc/<pid>/limits` | processes × nofile per reservation, with the process count bound by a typed, read-back mechanism or taken as `pids` |
| Disk | copied or reflinked read-only image, guest tmpfs, bounded host files, project quotas, fixed volumes | the sum of the caps those mechanisms enforce, the image counted per guest |
| Kernel headroom | nothing | a labelled reserve |

## 8. What is not attributed

`AttributionScope` on every plan states: VMM threads and the one identified
PIT helper share the guest's cgroup quota. Guest-induced host work outside any
cgroup is **not** bounded or attributed by this plan: hard and soft interrupt
handling, KVM work on other kernel threads, page-cache and reclaim work the
kernel does on the guest's behalf, and any kernel task that is not the
identified helper. The kernel headroom is a reserve for that work, not a
measurement of it. A plan does not prove the host cannot be saturated or
cannot OOM.

## 9. Out of this slice

Snapshot admission (pristine warm templates, bounded pool, fresh post-restore
identity, entropy, clock and VMGenID, failed-restore cleanup), independent
orphan recovery (finding owned VMM/helper/service cohorts, jails, namespaces
and stale uid claims after a crash, reclaiming only owned resources), the
readback of service cgroups and of reflink extent sharing, and the measurement
of the real VMM overhead remain M5 work for the helper. This crate's
stop-readback validation is the acceptance predicate those paths will call;
it does not implement them. Live `/proc` reading, root operations and the
saturation tests are the helper's.

## 10. M5 bullet map

| M5 acceptance bullet | Section |
| --- | --- |
| Capacity uses hard caps plus service/kernel headroom rather than summed idle RSS | 3 |
| CPU/memory/PID/FD/disk caps; startup readback | 2, 3, 6, 7 |
| PIT ambiguity refuses without moving unrelated tasks | 5 |
| Unknown or missing facts fail closed | 1, 3 (rule 8), 6 |
| Development versus production mitigation outcome explicit | 4 |
| Controls do not prove all guest-induced host work is attributed | 8 |
| Independent readback finds no owned cohort, jail, namespace or stale uid claim | 6 |
| Pinned manifests, snapshots, orphan recovery, saturation, lifecycle interruption | 9 (out of this slice) |
