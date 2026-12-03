//! The one refusal type and the stable names it carries.
//!
//! Callers match on variants, never on the rendered text. Every name enum renders to a fixed
//! lower-case word so receipts are stable across releases.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ratio::Ratio;

/// Why a plan, a fact set, a PIT attribution or a readback was refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum AdmissionError {
    /// A host fact was not provided. Nothing is defaulted.
    #[error("missing host fact: {fact}")]
    MissingFact {
        /// The fact.
        fact: Fact,
    },
    /// A fact was provided but is malformed or contradicts another fact.
    #[error("inconsistent host fact {fact}: {detail}")]
    InconsistentFact {
        /// The fact.
        fact: Fact,
        /// What was wrong.
        detail: String,
    },
    /// Checked arithmetic overflowed while summing a quantity.
    #[error("arithmetic overflow computing {quantity}")]
    Overflow {
        /// The quantity being summed.
        quantity: Quantity,
    },
    /// A recipe or reservation violates a provider bound.
    #[error("invalid {subject} recipe: {fault}")]
    InvalidRecipe {
        /// Whose recipe.
        subject: Subject,
        /// The violated bound.
        fault: RecipeFault,
    },
    /// A disk or scratch mechanism the planner does not know how to bound.
    #[error("unsupported {subject} enforcement: {mechanism}")]
    UnsupportedEnforcement {
        /// Whose recipe.
        subject: Subject,
        /// The mechanism as named by the recipe.
        mechanism: String,
    },
    /// The workload needs more than the effective cap.
    #[error("{cap} cap exceeded: required {required}, available {available}")]
    CapExceeded {
        /// The cap.
        cap: Cap,
        /// The sum required.
        required: Ratio,
        /// The effective budget.
        available: Ratio,
    },
    /// The manifest names no agents.
    #[error("the workload names no agent guests")]
    EmptyWorkload,
    /// Live and replay world guests are not paired one to one.
    #[error("world guests unpaired: {live} live, {replay} replay")]
    WorldGuestsUnpaired {
        /// Live world guests.
        live: u32,
        /// Replay world guests.
        replay: u32,
    },
    /// The host kernel is not one the PIT accounting argument was reviewed on.
    #[error("host kernel {release} is not a reviewed release")]
    KernelNotReviewed {
        /// The host's release string.
        release: String,
    },
    /// Production admission with SMT enabled.
    #[error("SMT is enabled; production admission requires it disabled")]
    SmtEnabledInProduction,
    /// Production admission with guest-visible topology.
    #[error("CPU topology is guest-visible; production admission requires host attestation")]
    TopologyNotAttested,
    /// Production admission without clean kernel texts and every physical attestation.
    #[error("production mitigations unverified: {}", blockers.join("; "))]
    ProductionMitigationUnverified {
        /// Every blocker found.
        blockers: Vec<String>,
    },
    /// More than one new PIT kernel task appeared; none is moved.
    #[error("ambiguous PIT ownership: {candidates} new kernel tasks")]
    PitAmbiguous {
        /// How many candidates appeared.
        candidates: usize,
    },
    /// No new PIT kernel task appeared.
    #[error("no new PIT kernel task after VMM start")]
    PitMissing,
    /// The one candidate is not a root-cgroup `kvm-pit/` kernel thread.
    #[error("new task {pid} is not a root-cgroup kvm-pit kernel thread")]
    PitNotRootKernelTask {
        /// Its pid.
        pid: u32,
    },
    /// A read-back value differs from the admitted plan.
    #[error("readback mismatch on {field}: expected {expected}, read {actual}")]
    ReadbackMismatch {
        /// The field.
        field: ReadbackField,
        /// What the plan requires.
        expected: String,
        /// What was read.
        actual: String,
    },
    /// A read-back value could not be obtained; unknown refuses.
    #[error("readback incomplete: {field} unknown")]
    ReadbackIncomplete {
        /// The field.
        field: ReadbackField,
    },
    /// Something owned is still present after stop.
    #[error("stop residue: {residue} still present")]
    StopResidue {
        /// What remained.
        residue: Residue,
    },
}

macro_rules! names {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        #[allow(missing_docs)]
        pub enum $name { $($variant),+ }

        impl $name {
            /// The stable name.
            pub const fn name(self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.name())
            }
        }
    };
}

names! {
    /// A host fact the planner requires.
    Fact {
        PhysicalCores => "physical_cores",
        Smt => "smt",
        Topology => "topology",
        OnlineCpus => "online_cpus",
        CpusetEffectiveCpus => "cpuset_effective_cpus",
        Ancestors => "cgroup_ancestors",
        SiblingCpuReservations => "sibling_cpu_reservations",
        MemTotal => "mem_total_bytes",
        RunRootFree => "run_root_free_bytes",
        NrOpen => "nr_open",
        FileMax => "file_max",
        PidMax => "pid_max",
        ThreadsMax => "threads_max",
        TasksInUse => "tasks_in_use",
        KernelRelease => "kernel_release",
        Mitigation => "mitigation",
    }
}

names! {
    /// A summed quantity.
    Quantity {
        Cpu => "cpu",
        Memory => "memory",
        Pids => "pids",
        Fds => "fds",
        Disk => "disk",
    }
}

names! {
    /// An effective cap.
    Cap {
        Cpu => "cpu",
        Memory => "memory",
        Pids => "pids",
        Fds => "fds",
        Disk => "disk",
    }
}

names! {
    /// Whose recipe or reservation.
    Subject {
        Agent => "agent",
        World => "world",
        Edge => "edge",
        WorldServer => "world-server",
        Gateway => "gateway",
        Witness => "witness",
        Helper => "helper",
        Coordinator => "coordinator",
        Observer => "observer",
        Kernel => "kernel",
    }
}

names! {
    /// A violated recipe bound.
    RecipeFault {
        VcpusOutOfRange => "vcpus outside 1..=32",
        QuotaBelowMinimum => "cpu quota below 1000 us",
        PeriodOutOfRange => "cpu period outside 1000..=1000000 us",
        RateExceedsVcpus => "cpu rate exceeds the vcpu count",
        GuestMemoryBelowMinimum => "guest memory below 128 MiB",
        GuestMemoryNotMibAligned => "guest memory is not a whole number of MiB",
        ZeroVmmOverhead => "zero VMM overhead is unknown, not measured",
        ZeroMemory => "zero memory reservation",
        PidsBelowVcpus => "pids below vcpus + 2",
        ZeroPids => "zero pids",
        ZeroNofile => "zero nofile",
        NofileAboveNrOpen => "nofile above the host nr_open",
        FdProcessesOutOfRange => "fd process count outside 1..=pids",
        EmptyFileName => "bounded host file without a name",
        WarmFileDeclared => "a warm snapshot host file declared by hand instead of by agent_templated",
        EmptyCgroupPath => "service without an absolute cgroup path",
        DuplicateCgroupPath => "two services name one cgroup",
    }
}

names! {
    /// A field read back after start or stop.
    ReadbackField {
        Controllers => "cgroup.controllers",
        CpuMax => "cpu.max",
        MemoryMax => "memory.max",
        MemorySwapMax => "memory.swap.max",
        MemoryOomGroup => "memory.oom.group",
        PidsMax => "pids.max",
        CgroupProcs => "cgroup.procs",
        CgroupPath => "cgroup path",
        PitHelperCgroup => "pit helper cgroup",
        VcpuCount => "vcpu_count",
        MemSizeMib => "mem_size_mib",
        Smt => "smt",
        Nofile => "RLIMIT_NOFILE",
        Seccomp => "seccomp",
        VmmProcess => "vmm process",
        UidProcesses => "uid processes",
        CgroupDir => "cgroup directory",
        JailDir => "jail directory",
        Netns => "network namespace",
        UidClaim => "uid claim",
        PitHelper => "pit helper",
    }
}

names! {
    /// Something owned that must be absent after stop.
    Residue {
        VmmProcess => "vmm process",
        UidProcesses => "uid processes",
        CgroupDir => "cgroup directory",
        JailDir => "jail directory",
        Netns => "network namespace",
        UidClaim => "uid claim",
        PitHelper => "pit helper",
    }
}
