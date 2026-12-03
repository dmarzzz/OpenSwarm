//! Host facts and the verified host profile.
//!
//! [`HostFacts`] has one `Option` per fact. [`HostProfile::from_facts`] refuses any `None`
//! ([`AdmissionError::MissingFact`]) and any self-contradiction
//! ([`AdmissionError::InconsistentFact`]). Nothing is defaulted.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{
    error::{AdmissionError, Fact},
    ratio::{CpuRate, Ratio},
};

/// Simultaneous multithreading, from `/sys/devices/system/cpu/smt/control`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Smt {
    /// `on`.
    Enabled,
    /// `off` or `forceoff`.
    Disabled,
    /// `notsupported` or `notimplemented`.
    NotSupported,
}

/// Where the core count and SMT state come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Topology {
    /// What the hypervisor shows a guest: not an attestation of the physical host.
    GuestVisible,
    /// The operator attested the physical host's topology out of band.
    HostAttested,
}

/// A cgroup limit file: `max` or a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Limit {
    /// No limit at this level.
    Max,
    /// The limit.
    Value(u64),
}

impl Limit {
    /// The smaller of a running minimum and this limit.
    pub fn min_with(self, current: u64) -> u64 {
        match self {
            Self::Max => current,
            Self::Value(v) => current.min(v),
        }
    }
}

/// An ancestor's `cpu.max`: `max period` or `quota period`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CpuMax {
    /// The quota.
    pub quota: Limit,
    /// The period, in microseconds.
    pub period_us: u64,
}

impl CpuMax {
    /// The rate as a rational; `None` when unlimited.
    pub fn rate(&self) -> Result<Option<Ratio>, AdmissionError> {
        // A zero period is malformed whether or not the quota is `max`.
        let Some(period) = Ratio::new(1, u128::from(self.period_us)) else {
            return Err(AdmissionError::InconsistentFact {
                fact: Fact::Ancestors,
                detail: "cpu.max with a zero period".to_string(),
            });
        };
        match self.quota {
            Limit::Max => Ok(None),
            Limit::Value(q) => period.checked_mul_int(q).map(Some),
        }
    }
}

/// CPU already promised to a cgroup beside the guests' parent that this manifest does not list
/// (`system.slice`, another tenant). Never a service in [`crate::ServiceHeadroom`]: that would
/// charge it twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiblingReservation {
    /// Its cgroup path.
    pub cgroup: String,
    /// Its `cpu.max`.
    pub cpu: CpuRate,
}

/// The limits of one cgroup between the root and the guests' parent, inclusive of the parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AncestorLimits {
    /// The cgroup path (`/firecracker`).
    pub path: String,
    /// `cpu.max`.
    pub cpu_max: CpuMax,
    /// `memory.max`.
    pub memory_max: Limit,
    /// `pids.max`.
    pub pids_max: Limit,
}

/// Which gate the plan is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MitigationMode {
    /// The development runtime: admitted with blockers listed, never a production claim.
    Development,
    /// Production: refused unless every text is clean and every physical attestation is present.
    Production,
}

/// A physical-host property a kernel cannot attest; the operator records it out of band.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PhysicalAttestation {
    /// Microcode is at the vendor's mitigated revision.
    Microcode,
    /// Firmware is at the vendor's mitigated revision.
    Firmware,
    /// SMT is disabled on the physical host.
    SmtDisabled,
    /// Memory hardware mitigations (for example, row-hammer) are in place.
    MemoryHardware,
}

impl PhysicalAttestation {
    /// Every attestation production requires.
    pub const ALL: [Self; 4] =
        [Self::Microcode, Self::Firmware, Self::SmtDisabled, Self::MemoryHardware];
}

/// The mitigation facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MitigationState {
    /// Which gate.
    pub mode: MitigationMode,
    /// `/sys/devices/system/cpu/vulnerabilities/<name>` texts.
    pub kernel_vulnerabilities: BTreeMap<String, String>,
    /// What the operator attested.
    pub physical_attested: BTreeSet<PhysicalAttestation>,
}

impl MitigationState {
    /// A kernel text that needs no blocker.
    pub fn is_clean(text: &str) -> bool {
        text.starts_with("Not affected") ||
            text.starts_with("Mitigation:") ||
            text.starts_with("KVM: Mitigation:")
    }
}

/// Every fact, each optional until verified.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFacts {
    /// Physical cores (guest-visible unless `topology` says otherwise).
    pub physical_cores: Option<u32>,
    /// SMT state.
    pub smt: Option<Smt>,
    /// Provenance of the two above.
    pub topology: Option<Topology>,
    /// Online logical CPUs.
    pub online_cpus: Option<u32>,
    /// CPUs in the guests' parent cgroup's `cpuset.cpus.effective`.
    pub cpuset_effective_cpus: Option<u32>,
    /// Every cgroup from the root's child down to the guests' parent. Empty when the parent is the
    /// root.
    pub ancestors: Option<Vec<AncestorLimits>>,
    /// CPU already promised to cgroups beside the parent that this manifest does not list.
    pub sibling_cpu_reservations: Option<Vec<SiblingReservation>>,
    /// `MemTotal`, in bytes.
    pub mem_total_bytes: Option<u64>,
    /// Free bytes at the run root.
    pub run_root_free_bytes: Option<u64>,
    /// `fs.nr_open`: the most one fd table may hold.
    pub nr_open: Option<u64>,
    /// `fs.file-max`: the system-wide open file ceiling.
    pub file_max: Option<u64>,
    /// `kernel.pid_max`: the pid namespace range.
    pub pid_max: Option<u64>,
    /// `kernel.threads-max`: the task ceiling.
    pub threads_max: Option<u64>,
    /// Tasks in use now.
    pub tasks_in_use: Option<u64>,
    /// `kernel.osrelease`.
    pub kernel_release: Option<String>,
    /// Mitigation facts.
    pub mitigation: Option<MitigationState>,
}

/// A verified host profile: every fact present and consistent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostProfile {
    /// Physical cores.
    pub physical_cores: u32,
    /// SMT state.
    pub smt: Smt,
    /// Provenance of the topology.
    pub topology: Topology,
    /// Online logical CPUs.
    pub online_cpus: u32,
    /// CPUs the guests' parent may use.
    pub cpuset_effective_cpus: u32,
    /// Ancestor limits, root's child first.
    pub ancestors: Vec<AncestorLimits>,
    /// CPU promised to unrelated siblings.
    pub sibling_cpu_reservations: Vec<SiblingReservation>,
    /// `MemTotal`.
    pub mem_total_bytes: u64,
    /// Free bytes at the run root.
    pub run_root_free_bytes: u64,
    /// `fs.nr_open`.
    pub nr_open: u64,
    /// `fs.file-max`.
    pub file_max: u64,
    /// `kernel.pid_max`.
    pub pid_max: u64,
    /// `kernel.threads-max`.
    pub threads_max: u64,
    /// Tasks in use.
    pub tasks_in_use: u64,
    /// Kernel release.
    pub kernel_release: String,
    /// Mitigation facts.
    pub mitigation: MitigationState,
}

fn need<T>(value: Option<T>, fact: Fact) -> Result<T, AdmissionError> {
    value.ok_or(AdmissionError::MissingFact { fact })
}

fn inconsistent(fact: Fact, detail: &str) -> AdmissionError {
    AdmissionError::InconsistentFact { fact, detail: detail.to_string() }
}

impl HostProfile {
    /// Verify every fact. Any `None` is [`AdmissionError::MissingFact`]; a contradiction is
    /// [`AdmissionError::InconsistentFact`].
    ///
    /// ```
    /// use openswarm_admission::{AdmissionError, Fact, HostFacts, HostProfile};
    ///
    /// let err = HostProfile::from_facts(HostFacts::default()).unwrap_err();
    /// assert_eq!(err, AdmissionError::MissingFact { fact: Fact::PhysicalCores });
    /// ```
    pub fn from_facts(facts: HostFacts) -> Result<Self, AdmissionError> {
        let physical_cores = need(facts.physical_cores, Fact::PhysicalCores)?;
        let smt = need(facts.smt, Fact::Smt)?;
        let topology = need(facts.topology, Fact::Topology)?;
        let online_cpus = need(facts.online_cpus, Fact::OnlineCpus)?;
        let cpuset_effective_cpus = need(facts.cpuset_effective_cpus, Fact::CpusetEffectiveCpus)?;
        let ancestors = need(facts.ancestors, Fact::Ancestors)?;
        let sibling_cpu_reservations =
            need(facts.sibling_cpu_reservations, Fact::SiblingCpuReservations)?;
        let mem_total_bytes = need(facts.mem_total_bytes, Fact::MemTotal)?;
        let run_root_free_bytes = need(facts.run_root_free_bytes, Fact::RunRootFree)?;
        let nr_open = need(facts.nr_open, Fact::NrOpen)?;
        let file_max = need(facts.file_max, Fact::FileMax)?;
        let pid_max = need(facts.pid_max, Fact::PidMax)?;
        let threads_max = need(facts.threads_max, Fact::ThreadsMax)?;
        let tasks_in_use = need(facts.tasks_in_use, Fact::TasksInUse)?;
        let kernel_release = need(facts.kernel_release, Fact::KernelRelease)?;
        let mitigation = need(facts.mitigation, Fact::Mitigation)?;

        if physical_cores == 0 {
            return Err(inconsistent(Fact::PhysicalCores, "zero physical cores"));
        }
        if online_cpus < physical_cores {
            return Err(inconsistent(Fact::OnlineCpus, "fewer online CPUs than physical cores"));
        }
        // Only an attested topology makes a claim about SMT; a guest-visible one is recorded as
        // unknown and never relabelled verified-off from virtual CPUs.
        if topology == Topology::HostAttested {
            match smt {
                Smt::Enabled if online_cpus == physical_cores => {
                    return Err(inconsistent(Fact::Smt, "SMT enabled but one CPU per core"));
                }
                Smt::Disabled | Smt::NotSupported if online_cpus != physical_cores => {
                    return Err(inconsistent(Fact::Smt, "SMT off but more CPUs than cores"));
                }
                _ => {}
            }
        }
        if cpuset_effective_cpus == 0 || cpuset_effective_cpus > online_cpus {
            return Err(inconsistent(Fact::CpusetEffectiveCpus, "outside 1..=online_cpus"));
        }
        for ancestor in &ancestors {
            if ancestor.path.is_empty() || !ancestor.path.starts_with('/') {
                return Err(inconsistent(Fact::Ancestors, "ancestor path is not absolute"));
            }
            ancestor.cpu_max.rate()?;
        }
        for sibling in &sibling_cpu_reservations {
            if sibling.cpu.ratio().is_none() {
                return Err(inconsistent(Fact::SiblingCpuReservations, "zero period"));
            }
            if !sibling.cgroup.starts_with('/') {
                return Err(inconsistent(Fact::SiblingCpuReservations, "path is not absolute"));
            }
        }
        if mem_total_bytes == 0 {
            return Err(inconsistent(Fact::MemTotal, "zero MemTotal"));
        }
        if nr_open == 0 {
            return Err(inconsistent(Fact::NrOpen, "zero nr_open"));
        }
        if file_max == 0 {
            return Err(inconsistent(Fact::FileMax, "zero file-max"));
        }
        if pid_max < 2 {
            return Err(inconsistent(Fact::PidMax, "pid_max below 2"));
        }
        if threads_max == 0 {
            return Err(inconsistent(Fact::ThreadsMax, "zero threads-max"));
        }
        if tasks_in_use > pid_max.min(threads_max) {
            return Err(inconsistent(Fact::TasksInUse, "more tasks in use than the task ceiling"));
        }
        if kernel_release.trim().is_empty() || kernel_release.len() > 256 {
            return Err(inconsistent(Fact::KernelRelease, "empty or oversized release"));
        }
        if mitigation.kernel_vulnerabilities.len() > 64 ||
            mitigation
                .kernel_vulnerabilities
                .iter()
                .any(|(k, v)| k.is_empty() || k.len() > 64 || v.is_empty() || v.len() > 512)
        {
            return Err(inconsistent(Fact::Mitigation, "malformed vulnerability observations"));
        }

        Ok(Self {
            physical_cores,
            smt,
            topology,
            online_cpus,
            cpuset_effective_cpus,
            ancestors,
            sibling_cpu_reservations,
            mem_total_bytes,
            run_root_free_bytes,
            nr_open,
            file_max,
            pid_max,
            threads_max,
            tasks_in_use,
            kernel_release,
            mitigation,
        })
    }
}
