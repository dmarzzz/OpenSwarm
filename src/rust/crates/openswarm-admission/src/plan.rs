//! The planner: recipes and reservations in, fixed per-recipe limits out, or a refusal.
//!
//! [`CgroupLimits`] is the serializable seam the launcher consumes: `snake_case` field and
//! variant names, listed in `src/docs/RUST_ADMISSION.md`. Its `expected_readback` is what
//! [`crate::validate_start_readback`] checks after start.

use serde::{Deserialize, Serialize};

use crate::{
    error::{AdmissionError, Cap, Fact, Quantity, RecipeFault, Subject},
    host::{HostProfile, MitigationMode, MitigationState, PhysicalAttestation, Smt, Topology},
    manifest::{
        BoundedFile, DiskEnforcement, FdTopology, GuestDisk, GuestRecipe, KernelHeadroom, Policy,
        Reservation, RootDrive, Scratch, ServiceHeadroom, WorkloadManifest, CPU_PERIOD_US,
        MIN_GUEST_MEMORY_BYTES, MIN_QUOTA_US, PERIOD_RANGE_US, SNAPSHOT_MEMORY, SNAPSHOT_STATE,
        SNAPSHOT_STATE_BYTES, TEMPLATE_STORE, VCPU_RANGE,
    },
    ratio::{CpuRate, Ratio},
};

const MIB: u64 = 1 << 20;

/// Controllers every jail cgroup must have enabled.
pub const REQUIRED_CONTROLLERS: [&str; 3] = ["cpu", "memory", "pids"];

/// `machine-config` as the helper writes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct VmmProfile {
    /// `vcpu_count`.
    pub vcpus: u32,
    /// `mem_size_mib`, in bytes; a whole number of MiB.
    pub guest_memory_bytes: u64,
    /// `smt`; always `false`.
    pub smt: bool,
}

impl VmmProfile {
    /// `mem_size_mib`. Exact: the recipe is refused unless the bytes are MiB-aligned.
    pub fn mem_size_mib(&self) -> u64 {
        self.guest_memory_bytes / MIB
    }
}

/// What the helper must read back after start, rendered exactly as the kernel files show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ExpectedReadback {
    /// Controllers that must appear in the jail cgroup's `cgroup.controllers`.
    pub controllers: Vec<String>,
    /// `cpu.max` text.
    pub cpu_max: String,
    /// `memory.max` text.
    pub memory_max: String,
    /// `memory.swap.max` text.
    pub memory_swap_max: String,
    /// `memory.oom.group` text.
    pub memory_oom_group: String,
    /// `pids.max` text.
    pub pids_max: String,
    /// The VMM's `RLIMIT_NOFILE` hard limit from `/proc/<pid>/limits`.
    pub nofile: u64,
    /// Whether every VMM thread must show `Seccomp: 2`.
    pub seccomp_filter_required: bool,
    /// `machine-config.vcpu_count`.
    pub vcpu_count: u32,
    /// `machine-config.mem_size_mib`.
    pub mem_size_mib: u64,
    /// `machine-config.smt`.
    pub smt: bool,
}

/// The fixed limits for one kind of guest. The helper writes these verbatim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CgroupLimits {
    /// `cpu.max`.
    pub cpu_max: CpuRate,
    /// `memory.max`.
    pub memory_max_bytes: u64,
    /// `memory.swap.max`; always 0.
    pub memory_swap_max_bytes: u64,
    /// `memory.oom.group`; always on.
    pub memory_oom_group: bool,
    /// `pids.max`.
    pub pids_max: u64,
    /// `RLIMIT_NOFILE`.
    pub nofile: u64,
    /// How `nofile` aggregates.
    pub fd_topology: FdTopology,
    /// The aggregate charged against `file-max`.
    pub fd_aggregate: u64,
    /// The disk mechanisms.
    pub disk: GuestDisk,
    /// Host bytes those mechanisms can use.
    pub host_disk_bytes: u64,
    /// The VMM profile.
    pub vmm: VmmProfile,
    /// What to read back.
    pub expected_readback: ExpectedReadback,
}

impl CgroupLimits {
    /// The exact `cpu.max` text.
    pub fn cpu_max_line(&self) -> String {
        self.cpu_max.cpu_max_line()
    }

    /// The exact `memory.max` text.
    pub fn memory_max_line(&self) -> String {
        self.memory_max_bytes.to_string()
    }

    /// The exact `memory.swap.max` text.
    pub fn memory_swap_max_line(&self) -> String {
        self.memory_swap_max_bytes.to_string()
    }

    /// The exact `memory.oom.group` text.
    pub fn memory_oom_group_line(&self) -> String {
        if self.memory_oom_group {
            "1".to_string()
        } else {
            "0".to_string()
        }
    }

    /// The exact `pids.max` text.
    pub fn pids_max_line(&self) -> String {
        self.pids_max.to_string()
    }
}

/// How many guests of each kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Counts {
    /// Agent guests.
    pub agents: u32,
    /// Live world guests.
    pub live_world_guests: u32,
    /// Replay world guests.
    pub replay_world_guests: u32,
}

/// The five sums, or the five effective caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Amounts {
    /// CPUs, exact.
    pub cpu: Ratio,
    /// Bytes.
    pub memory_bytes: u64,
    /// Tasks.
    pub pids: u64,
    /// Descriptors.
    pub fds: u64,
    /// Bytes at the run root.
    pub disk_bytes: u64,
}

/// What the plan knows about the physical CPU topology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhysicalTopology {
    /// The facts are guest-visible; the physical host's cores and SMT state are unknown.
    Unknown,
    /// The operator attested the physical host.
    Attested {
        /// Physical cores.
        physical_cores: u32,
        /// SMT state.
        smt: Smt,
    },
}

/// The explicit mitigation outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MitigationOutcome {
    /// Admitted for development only; never a security acceptance.
    Development {
        /// Always `false`.
        security_acceptance: bool,
        /// What is known about the physical topology.
        physical_topology: PhysicalTopology,
        /// Kernel texts that are not clean, recorded honestly.
        blockers: Vec<String>,
        /// What this plan cannot verify.
        unverified: Vec<String>,
    },
    /// Admitted for production: every text clean, every attestation recorded.
    Production {
        /// Always `true`.
        security_acceptance: bool,
        /// The attested topology.
        physical_topology: PhysicalTopology,
        /// What was verified.
        verified: Vec<String>,
    },
}

/// What the plan bounds and what it does not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AttributionScope {
    /// Bounded by the admitted caps.
    pub bounded: Vec<String>,
    /// Guest-induced host work the caps do not attribute.
    pub not_attributed: Vec<String>,
    /// What the kernel headroom is.
    pub reserve: String,
}

impl AttributionScope {
    /// The M5 scope statement.
    pub fn m5() -> Self {
        Self {
            bounded: vec![
                "VMM threads under the jail's cpu.max, memory.max, pids.max".to_string(),
                "the one identified kvm-pit helper placed in the jail's cgroup".to_string(),
                "host service cgroups under their reservations".to_string(),
            ],
            not_attributed: vec![
                "hard and soft interrupt handling for guest I/O and timers".to_string(),
                "KVM work on kernel threads other than the identified PIT helper".to_string(),
                "page-cache, reclaim and compaction work done on the guest's behalf".to_string(),
                "any host work outside a cgroup the plan names".to_string(),
            ],
            reserve: "the kernel headroom is a reserve for unattributed work, not a measurement \
                      of it; the plan does not prove the host cannot saturate or OOM"
                .to_string(),
        }
    }
}

/// An admitted plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AdmittedPlan {
    /// The counts.
    pub counts: Counts,
    /// Limits for every agent guest.
    pub agent_limits: CgroupLimits,
    /// Limits for every world guest.
    pub world_limits: CgroupLimits,
    /// The sums.
    pub totals: Amounts,
    /// The effective caps the sums were checked against.
    pub budgets: Amounts,
    /// The mitigation outcome.
    pub mitigation: MitigationOutcome,
    /// The attribution scope.
    pub attribution: AttributionScope,
    /// The reviewed kernel the plan is for: a pin for this worker, not a support claim.
    pub kernel_release: String,
}

fn overflow(quantity: Quantity) -> AdmissionError {
    AdmissionError::Overflow { quantity }
}

fn add(quantity: Quantity, a: u64, b: u64) -> Result<u64, AdmissionError> {
    a.checked_add(b).ok_or_else(|| overflow(quantity))
}

fn mul(quantity: Quantity, a: u64, b: u64) -> Result<u64, AdmissionError> {
    a.checked_mul(b).ok_or_else(|| overflow(quantity))
}

fn invalid(subject: Subject, fault: RecipeFault) -> AdmissionError {
    AdmissionError::InvalidRecipe { subject, fault }
}

fn check_rate(subject: Subject, cpu: &CpuRate) -> Result<Ratio, AdmissionError> {
    if !PERIOD_RANGE_US.contains(&cpu.period_us) {
        return Err(invalid(subject, RecipeFault::PeriodOutOfRange));
    }
    if cpu.quota_us < MIN_QUOTA_US {
        return Err(invalid(subject, RecipeFault::QuotaBelowMinimum));
    }
    cpu.ratio().ok_or_else(|| invalid(subject, RecipeFault::PeriodOutOfRange))
}

fn fd_aggregate(
    subject: Subject,
    pids: u64,
    nofile: u64,
    topology: &FdTopology,
    nr_open: u64,
) -> Result<u64, AdmissionError> {
    if nofile == 0 {
        return Err(invalid(subject, RecipeFault::ZeroNofile));
    }
    if nofile > nr_open {
        return Err(invalid(subject, RecipeFault::NofileAboveNrOpen));
    }
    let processes = match topology {
        FdTopology::PidsTimesNofile => pids,
        FdTopology::Processes { count, .. } => {
            if *count == 0 || *count > pids {
                return Err(invalid(subject, RecipeFault::FdProcessesOutOfRange));
            }
            *count
        }
    };
    mul(Quantity::Fds, processes, nofile)
}

/// C11 warm charges (RUST_SNAPSHOTS.md §1 "Bounds", §3). A cold recipe is returned unchanged
/// and no store is charged. A templated agent recipe gains `snapshot_memory` + `snapshot_state`
/// per guest; `template_store` (guest memory + state) is returned to be charged once. A manifest
/// that names any of the three by hand is refused either way: the flag is the only switch.
fn templated(
    recipe: &GuestRecipe,
    templated: bool,
) -> Result<(GuestRecipe, Option<BoundedFile>), AdmissionError> {
    let warm = [TEMPLATE_STORE, SNAPSHOT_MEMORY, SNAPSHOT_STATE];
    if recipe.disk.host_files.iter().any(|f| warm.contains(&f.name.as_str())) {
        return Err(invalid(Subject::Agent, RecipeFault::WarmFileDeclared));
    }
    if !templated {
        return Ok((recipe.clone(), None));
    }
    let memory = recipe.guest_memory_bytes;
    let mut recipe = recipe.clone();
    recipe.disk.host_files.extend([
        BoundedFile { name: SNAPSHOT_MEMORY.into(), cap_bytes: memory },
        BoundedFile { name: SNAPSHOT_STATE.into(), cap_bytes: SNAPSHOT_STATE_BYTES },
    ]);
    let store = BoundedFile {
        name: TEMPLATE_STORE.into(),
        cap_bytes: add(Quantity::Disk, memory, SNAPSHOT_STATE_BYTES)?,
    };
    Ok((recipe, Some(store)))
}

fn sum_files(subject: Subject, files: &[BoundedFile]) -> Result<u64, AdmissionError> {
    let mut total = 0u64;
    for file in files {
        if file.name.trim().is_empty() {
            return Err(invalid(subject, RecipeFault::EmptyFileName));
        }
        total = add(Quantity::Disk, total, file.cap_bytes)?;
    }
    Ok(total)
}

fn guest_disk_bytes(subject: Subject, disk: &GuestDisk) -> Result<u64, AdmissionError> {
    let unsupported = |mechanism: &str| AdmissionError::UnsupportedEnforcement {
        subject,
        mechanism: mechanism.to_string(),
    };
    // A bind-mounted image is one sealed inode every jail shares: nothing per guest. A copy or a
    // reflink is never hard-linked; worst-case physical use is the whole image per guest until
    // reflink sharing is verified by a later readback.
    let mut total = match disk.root_drive {
        RootDrive::SharedReadOnly { .. } => 0,
        RootDrive::ReadOnlyCopy { image_bytes } | RootDrive::ReadOnlyReflink { image_bytes } => {
            image_bytes
        }
        RootDrive::Writable => return Err(unsupported("writable root drive")),
    };
    total = match disk.scratch {
        Scratch::GuestTmpfsBoundedByVm => total,
        Scratch::HostFile { bytes } => add(Quantity::Disk, total, bytes)?,
        Scratch::Unenforced => return Err(unsupported("unenforced scratch")),
    };
    add(Quantity::Disk, total, sum_files(subject, &disk.host_files)?)
}

fn service_disk_bytes(subject: Subject, disk: &DiskEnforcement) -> Result<u64, AdmissionError> {
    match disk {
        DiskEnforcement::ProjectQuota { bytes } | DiskEnforcement::FixedSizeVolume { bytes } => {
            Ok(*bytes)
        }
        DiskEnforcement::BoundedFiles(files) => sum_files(subject, files),
        DiskEnforcement::Unenforced => Err(AdmissionError::UnsupportedEnforcement {
            subject,
            mechanism: "unenforced service disk".to_string(),
        }),
    }
}

/// One guest's limits and its per-guest cost.
fn guest_limits(
    subject: Subject,
    recipe: &GuestRecipe,
    host: &HostProfile,
) -> Result<(CgroupLimits, Amounts), AdmissionError> {
    if !VCPU_RANGE.contains(&recipe.vcpus) {
        return Err(invalid(subject, RecipeFault::VcpusOutOfRange));
    }
    let rate = check_rate(subject, &recipe.cpu)?;
    // The quota is the cap; the vCPU count only bounds it from above (a guest cannot run more
    // than its vCPUs). It is never substituted for the quota.
    if !rate.le(&Ratio::from_int(u64::from(recipe.vcpus)))? {
        return Err(invalid(subject, RecipeFault::RateExceedsVcpus));
    }
    if recipe.guest_memory_bytes < MIN_GUEST_MEMORY_BYTES {
        return Err(invalid(subject, RecipeFault::GuestMemoryBelowMinimum));
    }
    if !recipe.guest_memory_bytes.is_multiple_of(MIB) {
        return Err(invalid(subject, RecipeFault::GuestMemoryNotMibAligned));
    }
    if recipe.vmm_overhead_bytes == 0 {
        return Err(invalid(subject, RecipeFault::ZeroVmmOverhead));
    }
    let memory_max_bytes =
        add(Quantity::Memory, recipe.guest_memory_bytes, recipe.vmm_overhead_bytes)?;
    let min_pids = add(Quantity::Pids, u64::from(recipe.vcpus), 2)?;
    if recipe.pids < min_pids {
        return Err(invalid(subject, RecipeFault::PidsBelowVcpus));
    }
    let fd_aggregate =
        fd_aggregate(subject, recipe.pids, recipe.nofile, &recipe.fd_topology, host.nr_open)?;
    let host_disk_bytes = guest_disk_bytes(subject, &recipe.disk)?;
    let vmm = VmmProfile {
        vcpus: recipe.vcpus,
        guest_memory_bytes: recipe.guest_memory_bytes,
        smt: false,
    };
    let expected_readback = ExpectedReadback {
        controllers: REQUIRED_CONTROLLERS.iter().map(|c| c.to_string()).collect(),
        cpu_max: recipe.cpu.cpu_max_line(),
        memory_max: memory_max_bytes.to_string(),
        memory_swap_max: "0".to_string(),
        memory_oom_group: "1".to_string(),
        pids_max: recipe.pids.to_string(),
        nofile: recipe.nofile,
        seccomp_filter_required: recipe.fd_topology.seccomp_filter_required(),
        vcpu_count: vmm.vcpus,
        mem_size_mib: vmm.mem_size_mib(),
        smt: vmm.smt,
    };
    let limits = CgroupLimits {
        cpu_max: recipe.cpu,
        memory_max_bytes,
        memory_swap_max_bytes: 0,
        memory_oom_group: true,
        pids_max: recipe.pids,
        nofile: recipe.nofile,
        fd_topology: recipe.fd_topology.clone(),
        fd_aggregate,
        disk: recipe.disk.clone(),
        host_disk_bytes,
        vmm,
        expected_readback,
    };
    let cost = Amounts {
        cpu: rate,
        memory_bytes: memory_max_bytes,
        pids: recipe.pids,
        fds: fd_aggregate,
        disk_bytes: host_disk_bytes,
    };
    Ok((limits, cost))
}

fn reservation_cost(
    subject: Subject,
    r: &Reservation,
    host: &HostProfile,
) -> Result<Amounts, AdmissionError> {
    let cpu = check_rate(subject, &r.cpu)?;
    if r.memory_bytes == 0 {
        return Err(invalid(subject, RecipeFault::ZeroMemory));
    }
    if r.pids == 0 {
        return Err(invalid(subject, RecipeFault::ZeroPids));
    }
    if !r.cgroup.starts_with('/') {
        return Err(invalid(subject, RecipeFault::EmptyCgroupPath));
    }
    let fds = fd_aggregate(subject, r.pids, r.nofile, &r.fd_topology, host.nr_open)?;
    let disk_bytes = service_disk_bytes(subject, &r.disk)?;
    Ok(Amounts { cpu, memory_bytes: r.memory_bytes, pids: r.pids, fds, disk_bytes })
}

fn kernel_cost(k: &KernelHeadroom) -> Result<Amounts, AdmissionError> {
    let cpu =
        k.cpu.ratio().ok_or_else(|| invalid(Subject::Kernel, RecipeFault::PeriodOutOfRange))?;
    Ok(Amounts {
        cpu,
        memory_bytes: k.memory_bytes,
        pids: k.pids,
        fds: k.fds,
        disk_bytes: k.disk_bytes,
    })
}

fn accumulate(total: &mut Amounts, cost: &Amounts, times: u64) -> Result<(), AdmissionError> {
    total.cpu = total.cpu.checked_add(cost.cpu.checked_mul_int(times)?)?;
    total.memory_bytes = add(
        Quantity::Memory,
        total.memory_bytes,
        mul(Quantity::Memory, cost.memory_bytes, times)?,
    )?;
    total.pids = add(Quantity::Pids, total.pids, mul(Quantity::Pids, cost.pids, times)?)?;
    total.fds = add(Quantity::Fds, total.fds, mul(Quantity::Fds, cost.fds, times)?)?;
    total.disk_bytes =
        add(Quantity::Disk, total.disk_bytes, mul(Quantity::Disk, cost.disk_bytes, times)?)?;
    Ok(())
}

/// The effective caps: the minimum over every ceiling the kernel enforces.
fn budgets(host: &HostProfile) -> Result<Amounts, AdmissionError> {
    let mut cpu = Ratio::from_int(u64::from(host.online_cpus.min(host.cpuset_effective_cpus)));
    let mut memory_bytes = host.mem_total_bytes;
    let mut pids = host.pid_max.min(host.threads_max);
    for ancestor in &host.ancestors {
        if let Some(rate) = ancestor.cpu_max.rate()? {
            cpu = cpu.min(rate)?;
        }
        memory_bytes = ancestor.memory_max.min_with(memory_bytes);
        pids = ancestor.pids_max.min_with(pids);
    }
    for sibling in &host.sibling_cpu_reservations {
        let rate = sibling.cpu.ratio().ok_or_else(|| AdmissionError::InconsistentFact {
            fact: Fact::SiblingCpuReservations,
            detail: "zero period".to_string(),
        })?;
        cpu = cpu.checked_sub(rate)?.ok_or_else(|| AdmissionError::InconsistentFact {
            fact: Fact::SiblingCpuReservations,
            detail: "sibling reservations exceed the CPU ceiling".to_string(),
        })?;
    }
    // pid_max is a namespace range, not remaining capacity: subtract what is in use.
    let pids =
        pids.checked_sub(host.tasks_in_use).ok_or_else(|| AdmissionError::InconsistentFact {
            fact: Fact::TasksInUse,
            detail: "tasks in use exceed the pid ceiling".to_string(),
        })?;
    Ok(Amounts {
        cpu,
        memory_bytes,
        pids,
        fds: host.file_max,
        disk_bytes: host.run_root_free_bytes,
    })
}

fn mitigation_outcome(host: &HostProfile) -> Result<MitigationOutcome, AdmissionError> {
    let m = &host.mitigation;
    let mut blockers: Vec<String> = m
        .kernel_vulnerabilities
        .iter()
        .filter(|(_, text)| !MitigationState::is_clean(text))
        .map(|(name, text)| format!("{name}: {text}"))
        .collect();
    if m.kernel_vulnerabilities.is_empty() {
        blockers.push("no kernel vulnerability observations".to_string());
    }
    let physical_topology = match host.topology {
        Topology::GuestVisible => PhysicalTopology::Unknown,
        Topology::HostAttested => {
            PhysicalTopology::Attested { physical_cores: host.physical_cores, smt: host.smt }
        }
    };
    match m.mode {
        MitigationMode::Development => {
            let mut unverified = Vec::new();
            if host.topology == Topology::GuestVisible {
                unverified.push(
                    "CPU topology is guest-visible: core count and SMT state are what the \
                     hypervisor shows, not the physical host; physical topology unknown"
                        .to_string(),
                );
            }
            if host.smt == Smt::Enabled {
                unverified.push(
                    "SMT enabled: the CPU budget counts logical CPUs; siblings are not full cores"
                        .to_string(),
                );
            }
            unverified.extend([
                "physical host microcode and firmware".to_string(),
                "physical host SMT and memory hardware mitigations".to_string(),
                "complete Firecracker production-host recommendations".to_string(),
            ]);
            Ok(MitigationOutcome::Development {
                security_acceptance: false,
                physical_topology,
                blockers,
                unverified,
            })
        }
        MitigationMode::Production => {
            if host.smt == Smt::Enabled {
                return Err(AdmissionError::SmtEnabledInProduction);
            }
            if host.topology != Topology::HostAttested {
                return Err(AdmissionError::TopologyNotAttested);
            }
            for attestation in PhysicalAttestation::ALL {
                if !m.physical_attested.contains(&attestation) {
                    blockers.push(format!("physical attestation missing: {attestation:?}"));
                }
            }
            if !blockers.is_empty() {
                return Err(AdmissionError::ProductionMitigationUnverified { blockers });
            }
            let mut verified: Vec<String> =
                m.kernel_vulnerabilities.keys().map(|k| format!("kernel: {k}")).collect();
            verified.extend(PhysicalAttestation::ALL.iter().map(|a| format!("attested: {a:?}")));
            Ok(MitigationOutcome::Production {
                security_acceptance: true,
                physical_topology,
                verified,
            })
        }
    }
}

/// Decide. See the crate documentation for the worked example.
pub fn plan(
    host: &HostProfile,
    policy: &Policy,
    manifest: &WorkloadManifest,
    services: &ServiceHeadroom,
    kernel: &KernelHeadroom,
) -> Result<AdmittedPlan, AdmissionError> {
    if !policy.reviewed_kernel_releases.contains(&host.kernel_release) {
        return Err(AdmissionError::KernelNotReviewed { release: host.kernel_release.clone() });
    }
    let mitigation = mitigation_outcome(host)?;
    if manifest.agents == 0 {
        return Err(AdmissionError::EmptyWorkload);
    }
    if manifest.live_world_guests != manifest.replay_world_guests {
        return Err(AdmissionError::WorldGuestsUnpaired {
            live: manifest.live_world_guests,
            replay: manifest.replay_world_guests,
        });
    }
    // Every service cgroup is charged exactly once: not twice among the services, and never
    // again as a sibling reservation.
    let mut service_paths = std::collections::BTreeSet::new();
    for (subject, reservation) in services.each() {
        if !service_paths.insert(reservation.cgroup.as_str()) {
            return Err(invalid(subject, RecipeFault::DuplicateCgroupPath));
        }
    }
    for sibling in &host.sibling_cpu_reservations {
        if service_paths.contains(sibling.cgroup.as_str()) {
            return Err(AdmissionError::InconsistentFact {
                fact: Fact::SiblingCpuReservations,
                detail: format!("service cgroup charged twice: {}", sibling.cgroup),
            });
        }
    }
    let (agent_recipe, template_store) =
        templated(&manifest.agent_recipe, manifest.agent_templated)?;
    let (mut agent_limits, agent_cost) = guest_limits(Subject::Agent, &agent_recipe, host)?;
    if let Some(store) = &template_store {
        // Visible to the helper's charge check, but one template per run: charged once below,
        // never per guest.
        agent_limits.disk.host_files.push(store.clone());
    }
    let (world_limits, world_cost) = guest_limits(Subject::World, &manifest.world_recipe, host)?;

    if policy.cpu_overcommit == 0 ||
        (policy.cpu_overcommit > 1 && matches!(host.mitigation.mode, MitigationMode::Production))
    {
        return Err(AdmissionError::InconsistentFact {
            fact: Fact::OnlineCpus,
            detail: format!(
                "policy cpu_overcommit {} (1 = none; above 1 only in development mode)",
                policy.cpu_overcommit
            ),
        });
    }
    let mut totals = Amounts { cpu: Ratio::ZERO, memory_bytes: 0, pids: 0, fds: 0, disk_bytes: 0 };
    accumulate(&mut totals, &agent_cost, u64::from(manifest.agents))?;
    let agents_cpu = totals.cpu;
    let worlds = add(
        Quantity::Pids,
        u64::from(manifest.live_world_guests),
        u64::from(manifest.replay_world_guests),
    )?;
    accumulate(&mut totals, &world_cost, worlds)?;
    for (subject, reservation) in services.each() {
        accumulate(&mut totals, &reservation_cost(subject, reservation, host)?, 1)?;
    }
    accumulate(&mut totals, &kernel_cost(kernel)?, 1)?;
    if let Some(store) = &template_store {
        totals.disk_bytes = add(Quantity::Disk, totals.disk_bytes, store.cap_bytes)?;
    }

    let budgets = budgets(host)?;
    // Everything but the agents is charged at full rate; the agents' caps may add up to
    // `cpu_overcommit` times what is left (1: the plain sum must fit).
    let others_cpu = totals.cpu.checked_sub(agents_cpu)?.unwrap_or(Ratio::ZERO);
    let cpu_fits = match budgets.cpu.checked_sub(others_cpu)? {
        Some(left) => agents_cpu.le(&left.checked_mul_int(u64::from(policy.cpu_overcommit))?)?,
        None => false,
    };
    if !cpu_fits {
        return Err(AdmissionError::CapExceeded {
            cap: Cap::Cpu,
            required: totals.cpu,
            available: budgets.cpu,
        });
    }
    let checks = [
        (Cap::Memory, totals.memory_bytes, budgets.memory_bytes),
        (Cap::Pids, totals.pids, budgets.pids),
        (Cap::Fds, totals.fds, budgets.fds),
        (Cap::Disk, totals.disk_bytes, budgets.disk_bytes),
    ];
    for (cap, required, available) in checks {
        if required > available {
            return Err(AdmissionError::CapExceeded {
                cap,
                required: Ratio::from_int(required),
                available: Ratio::from_int(available),
            });
        }
    }

    Ok(AdmittedPlan {
        counts: Counts {
            agents: manifest.agents,
            live_world_guests: manifest.live_world_guests,
            replay_world_guests: manifest.replay_world_guests,
        },
        agent_limits,
        world_limits,
        totals,
        budgets,
        mitigation,
        attribution: AttributionScope::m5(),
        kernel_release: host.kernel_release.clone(),
    })
}

/// The provider's `cpu.max` for a whole number of CPUs at the standard period; `None` when the
/// count does not fit.
pub fn cpus(n: u64) -> Option<CpuRate> {
    Some(CpuRate { quota_us: n.checked_mul(CPU_PERIOD_US)?, period_us: CPU_PERIOD_US })
}
