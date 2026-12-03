//! The workload manifest, per-guest recipes, service and kernel headroom, and the policy.
//!
//! Every reservation names its enforcement: a CPU rate (the `cpu.max` the helper writes), a
//! memory cap, a pid cap, a per-process `nofile` with the fd topology that turns it into an
//! aggregate, and a disk mechanism. A number without a mechanism is not accepted.
//!
//! [`GuestRecipe`] is the serializable seam the root-frozen recipe carries: field names are the
//! Rust names in `snake_case`, enum variants are `snake_case` too, and `src/docs/RUST_ADMISSION.md`
//! lists them. The launcher consumes the matching [`crate::CgroupLimits`].

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::ratio::CpuRate;

/// The `cpu.max` period the Firecracker provider writes.
pub const CPU_PERIOD_US: u64 = 100_000;
/// The kernel's minimum `cpu.max` quota.
pub const MIN_QUOTA_US: u64 = 1_000;
/// The kernel's `cpu.max` period range.
pub const PERIOD_RANGE_US: std::ops::RangeInclusive<u64> = 1_000..=1_000_000;
/// Firecracker's vCPU range.
pub const VCPU_RANGE: std::ops::RangeInclusive<u32> = 1..=32;
/// The provider's minimum guest memory.
pub const MIN_GUEST_MEMORY_BYTES: u64 = 128 << 20;
/// C11's bound on one snapshot state file (`openswarm_sandbox::snapshot::STATE_MAX`): the
/// `snapshot_state` charge per clone and the state half of `template_store`.
pub const SNAPSHOT_STATE_BYTES: u64 = 16 << 20;
/// The host file holding the agent template (state + guest memory), once per run.
pub const TEMPLATE_STORE: &str = "template_store";
/// A restored clone's memory file, per agent guest.
pub const SNAPSHOT_MEMORY: &str = "snapshot_memory";
/// A restored clone's state file, per agent guest.
pub const SNAPSHOT_STATE: &str = "snapshot_state";

/// Why a reservation cannot hold more than its declared number of processes. Typed so the
/// readback can check it: a seccomp claim requires `Seccomp: 2` on the VMM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessBound {
    /// A seccomp filter denies `fork`, process `clone` and `execve` (Firecracker's own filter).
    SeccompFilterDeniesProcessCreation,
    /// A service manager's task limit (`TasksMax`) holds the process count.
    TasksMax,
}

/// How many fd tables a reservation can hold open at once.
///
/// `RLIMIT_NOFILE` bounds one fd table (one process; threads share it). A cgroup with `pids.max =
/// N` can therefore hold `N × nofile` descriptors unless something stops it making processes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FdTopology {
    /// The conservative bound: every pid could be a process.
    PidsTimesNofile,
    /// An explicit, checkable constraint on the process count. `1 ≤ count ≤ pids`.
    Processes {
        /// The most processes the reservation can hold.
        count: u64,
        /// What holds it there.
        bound: ProcessBound,
    },
}

impl FdTopology {
    /// Whether the readback must find a seccomp filter on the process.
    pub fn seccomp_filter_required(&self) -> bool {
        matches!(
            self,
            Self::Processes { bound: ProcessBound::SeccompFilterDeniesProcessCreation, .. }
        )
    }
}

/// A host-side file the helper caps (console, facts, output).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BoundedFile {
    /// The file's role.
    pub name: String,
    /// Its cap, in bytes.
    pub cap_bytes: u64,
}

/// The guest's root drive. The helper stages immutable images by a read-only bind mount of one
/// verified sealed copy, by copy or by reflink, never by hard link. A bind mount charges nothing
/// per guest (every jail shares the sealed inode, which exists before admission); a copy or a
/// reflink charges the whole image per guest, because reflink sharing is not verified before
/// start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootDrive {
    /// A read-only copy of the image in the jail: charged in full.
    ReadOnlyCopy {
        /// The image's size.
        image_bytes: u64,
    },
    /// A read-only reflink of the image: charged in full until a later readback verifies the
    /// extents are shared (out of this slice).
    ReadOnlyReflink {
        /// The image's size.
        image_bytes: u64,
    },
    /// A read-only bind mount of the sealed image into the jail: no host bytes per guest.
    SharedReadOnly {
        /// The image's size (the sealed copy's).
        image_bytes: u64,
    },
    /// A writable root: not bounded by anything the planner knows.
    Writable,
}

/// The guest's scratch space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scratch {
    /// tmpfs inside the guest, bounded by the VM's memory: nothing on the host.
    GuestTmpfsBoundedByVm,
    /// A fixed-size host file of this many bytes.
    HostFile {
        /// Its size.
        bytes: u64,
    },
    /// No mechanism.
    Unenforced,
}

/// How a guest's disk use is enforced, mechanism by mechanism.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct GuestDisk {
    /// The root drive.
    pub root_drive: RootDrive,
    /// The scratch.
    pub scratch: Scratch,
    /// Every capped host-side file.
    pub host_files: Vec<BoundedFile>,
}

/// How a service's disk use is enforced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskEnforcement {
    /// A filesystem project quota.
    ProjectQuota {
        /// Its hard limit.
        bytes: u64,
    },
    /// A fixed-size volume or image file.
    FixedSizeVolume {
        /// Its size.
        bytes: u64,
    },
    /// Capped files the service's own writer enforces.
    BoundedFiles(Vec<BoundedFile>),
    /// No mechanism.
    Unenforced,
}

/// One guest's recipe: what the helper will write for each guest of this kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct GuestRecipe {
    /// `machine-config.vcpu_count`. Not a CPU cap.
    pub vcpus: u32,
    /// `cpu.max`: the CPU cap.
    pub cpu: CpuRate,
    /// `machine-config.mem_size_mib`, in bytes; a whole number of MiB.
    pub guest_memory_bytes: u64,
    /// Firecracker's own memory on top; `memory.max` is the sum.
    pub vmm_overhead_bytes: u64,
    /// `pids.max`.
    pub pids: u64,
    /// `RLIMIT_NOFILE` of the VMM.
    pub nofile: u64,
    /// How `nofile` aggregates.
    pub fd_topology: FdTopology,
    /// Disk enforcement.
    pub disk: GuestDisk,
}

/// A host service's reservation: one cgroup, charged exactly once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Reservation {
    /// The service's cgroup path. Two services with one path, or a sibling reservation with a
    /// service's path, refuse: nothing is charged twice.
    pub cgroup: String,
    /// Its `cpu.max`.
    pub cpu: CpuRate,
    /// Its `memory.max`.
    pub memory_bytes: u64,
    /// Its `pids.max`.
    pub pids: u64,
    /// Its `RLIMIT_NOFILE`.
    pub nofile: u64,
    /// How `nofile` aggregates.
    pub fd_topology: FdTopology,
    /// Disk enforcement.
    pub disk: DiskEnforcement,
}

/// Reservations for every host service: the six nonroot roles (edge, world, gateway, witness,
/// coordinator, observer) and the root helper, each in its own cgroup, each charged exactly
/// once. Every real host process of a run is in one of these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ServiceHeadroom {
    /// The edge.
    pub edge: Reservation,
    /// The world server.
    pub world: Reservation,
    /// The gateway.
    pub gateway: Reservation,
    /// The witness: the independent history and replay-verification service.
    pub witness: Reservation,
    /// The coordinator (`openswarm run`): a real host process, charged here rather than left in
    /// the kernel reserve.
    pub coordinator: Reservation,
    /// The observer.
    pub observer: Reservation,
    /// The root lifecycle helper.
    pub helper: Reservation,
}

impl ServiceHeadroom {
    /// Every reservation with its subject.
    pub fn each(&self) -> [(crate::error::Subject, &Reservation); 7] {
        use crate::error::Subject;
        [
            (Subject::Edge, &self.edge),
            (Subject::WorldServer, &self.world),
            (Subject::Gateway, &self.gateway),
            (Subject::Witness, &self.witness),
            (Subject::Coordinator, &self.coordinator),
            (Subject::Observer, &self.observer),
            (Subject::Helper, &self.helper),
        ]
    }
}

/// A reserve for the kernel and unrelated host work. Nothing enforces it; the plan labels it a
/// reserve. No OpenSwarm process is accounted here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct KernelHeadroom {
    /// CPU reserved.
    pub cpu: CpuRate,
    /// Memory reserved.
    pub memory_bytes: u64,
    /// Tasks reserved.
    pub pids: u64,
    /// Descriptors reserved.
    pub fds: u64,
    /// Disk reserved at the run root.
    pub disk_bytes: u64,
}

/// The workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct WorkloadManifest {
    /// Agent guests.
    pub agents: u32,
    /// Their recipe.
    pub agent_recipe: GuestRecipe,
    /// Live world guests.
    pub live_world_guests: u32,
    /// Fresh replay world guests; one per live world.
    pub replay_world_guests: u32,
    /// The world guests' recipe.
    pub world_recipe: GuestRecipe,
    /// Whether the agent recipe is templated (C11 warm restore). When set, the plan adds
    /// `snapshot_memory` (guest memory) and `snapshot_state` (16 MiB) to every agent guest's
    /// host files and `template_store` (guest memory + 16 MiB) to the agent limits, charged once
    /// for the run. Absent (the default) leaves a cold plan byte-identical. World recipes are
    /// never templated.
    #[serde(default, skip_serializing_if = "is_false")]
    pub agent_templated: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// The run's pinned policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Policy {
    /// Kernel releases the PIT accounting argument was reviewed on. A release here is a pin for
    /// the worker it was reviewed on, not a general support claim for that version.
    pub reviewed_kernel_releases: BTreeSet<String>,
    /// How many times the host's CPU budget the agent VMs' CPU caps may add up to (1 = no
    /// overcommit, the default). Each agent VM keeps its full `cpu.max`; only the sum is allowed
    /// to exceed the cores, because an agent waits on its model nearly all the time (100
    /// agents capped at a quarter core each used about 0.08 core each, 2026-10-15). Services,
    /// world guests and the kernel reserve are never overcommitted. Production mode refuses
    /// any value above 1.
    #[serde(default = "no_overcommit")]
    pub cpu_overcommit: u32,
}

fn no_overcommit() -> u32 {
    1
}
