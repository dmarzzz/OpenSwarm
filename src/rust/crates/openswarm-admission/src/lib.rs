//! openswarm-admission: the capacity admission and readback planner for native runs
//! (`src/docs/RUST_ADMISSION.md`).
//!
//! Before a native run starts a guest, something has to decide that the host can hold every guest
//! and every service at hard limits the kernel enforces, and after each start and stop, that the
//! kernel did what was asked. This crate is that decision as pure data: the root lifecycle helper
//! (`openswarm-lifecycle`) and the native registration in `openswarm` call it with facts they
//! read, and `openswarm-sandbox` validates its readbacks. It depends on nothing in the workspace,
//! performs no I/O, needs no root and starts no process.
//!
//! ```text
//!   /proc and /sys text ──proc──► HostFacts ──HostProfile::from_facts──► a verified profile
//!   profile + Policy + WorkloadManifest + ServiceHeadroom + KernelHeadroom ──plan──► AdmittedPlan
//!     ──► CgroupLimits per recipe (cpu.max, memory.max, pids.max, nofile, disk) + ExpectedReadback
//!   after start ──validate_start_readback──► ok | AdmissionError
//!   after stop  ──validate_stop_readback──► ok | AdmissionError
//! ```
//!
//! [`HostFacts`] has one `Option` per fact and [`HostProfile::from_facts`] refuses any `None` or
//! self-contradiction; [`proc`] builds the facts from kernel file text the caller provides, each
//! text bounded at 64 KiB. A [`WorkloadManifest`] holds a [`GuestRecipe`] per guest role,
//! [`ServiceHeadroom`] one [`Reservation`] per host service and [`KernelHeadroom`] the one labelled
//! reserve; every reservation names its enforcement mechanism, and a number without one is not
//! accepted. [`plan()`] returns an [`AdmittedPlan`] with the fixed [`CgroupLimits`] the helper
//! writes, or a typed [`AdmissionError`] that names the cap, the subject and the amounts.
//! [`attribute_pit`] places exactly one new `kvm-pit` kernel thread or refuses. [`Ratio`] and
//! [`CpuRate`] are exact rationals with checked arithmetic, so ancestor cgroups with other periods
//! add correctly.
//!
//! Invariants: every fact is required and nothing is defaulted; every sum is checked and an
//! overflow refuses; every cap is a hard cap the kernel enforces; an unknown readback value
//! refuses, and success is never inferred from silence; a missing primitive (no cgroup v2
//! controller, an absent limit file) is a refusal in every profile; callers match on variants,
//! never on rendered text. The worked example from the design document, as a doctest: a 32-CPU,
//! 128 GiB host admits fifty agents and two world guests exactly at its CPU cap, and the
//! fifty-first agent is refused by name.
//!
//! ```
//! use std::collections::{BTreeMap, BTreeSet};
//!
//! use openswarm_admission::{
//!     plan, AdmissionError, AncestorLimits, BoundedFile, Cap, CpuMax, CpuRate, DiskEnforcement,
//!     FdTopology, GuestDisk, GuestRecipe, HostFacts, HostProfile, KernelHeadroom, Limit,
//!     MitigationMode, MitigationOutcome, MitigationState, Policy, ProcessBound, Ratio,
//!     Reservation, RootDrive, Scratch, ServiceHeadroom, Smt, Topology, WorkloadManifest,
//! };
//!
//! const MIB: u64 = 1 << 20;
//! let rate = |quota_us| CpuRate { quota_us, period_us: 100_000 };
//! let file = |name: &str, mib| BoundedFile { name: name.into(), cap_bytes: mib * MIB };
//! let one_process =
//!     FdTopology::Processes { count: 1, bound: ProcessBound::SeccompFilterDeniesProcessCreation };
//!
//! let host = HostProfile::from_facts(HostFacts {
//!     physical_cores: Some(16),
//!     smt: Some(Smt::Enabled),
//!     topology: Some(Topology::GuestVisible),
//!     online_cpus: Some(32),
//!     cpuset_effective_cpus: Some(32),
//!     ancestors: Some(vec![AncestorLimits {
//!         path: "/firecracker".into(),
//!         cpu_max: CpuMax { quota: Limit::Max, period_us: 100_000 },
//!         memory_max: Limit::Max,
//!         pids_max: Limit::Max,
//!     }]),
//!     sibling_cpu_reservations: Some(vec![]),
//!     mem_total_bytes: Some(128 << 30),
//!     run_root_free_bytes: Some(200 << 30),
//!     nr_open: Some(1_048_576),
//!     file_max: Some(8_388_608),
//!     pid_max: Some(4_194_304),
//!     threads_max: Some(1_031_486),
//!     tasks_in_use: Some(1_200),
//!     kernel_release: Some("6.8.0-142-generic".into()),
//!     mitigation: Some(MitigationState {
//!         mode: MitigationMode::Development,
//!         kernel_vulnerabilities: BTreeMap::from([
//!             ("spectre_v2".to_string(), "Mitigation: Enhanced / Automatic IBRS".to_string()),
//!             (
//!                 "mmio_stale_data".to_string(),
//!                 "Vulnerable: Clear CPU buffers attempted, no microcode".to_string(),
//!             ),
//!         ]),
//!         physical_attested: BTreeSet::new(),
//!     }),
//! })
//! .unwrap();
//! let policy = Policy {
//!     reviewed_kernel_releases: BTreeSet::from(["6.8.0-142-generic".to_string()]),
//!     cpu_overcommit: 1,
//! };
//!
//! let agent = GuestRecipe {
//!     vcpus: 1,
//!     cpu: rate(50_000),
//!     guest_memory_bytes: 1024 * MIB,
//!     vmm_overhead_bytes: 256 * MIB,
//!     pids: 64,
//!     nofile: 256,
//!     fd_topology: one_process.clone(),
//!     disk: GuestDisk {
//!         root_drive: RootDrive::ReadOnlyCopy { image_bytes: 64 * MIB },
//!         scratch: Scratch::GuestTmpfsBoundedByVm,
//!         host_files: vec![file("console", 1), file("facts", 1), file("output", 64)],
//!     },
//! };
//! let world = GuestRecipe {
//!     guest_memory_bytes: 512 * MIB,
//!     disk: GuestDisk {
//!         root_drive: RootDrive::ReadOnlyCopy { image_bytes: 64 * MIB },
//!         scratch: Scratch::GuestTmpfsBoundedByVm,
//!         host_files: vec![file("console", 1), file("facts", 1), file("output", 256)],
//!     },
//!     ..agent.clone()
//! };
//! let manifest = WorkloadManifest {
//!     agents: 50,
//!     agent_recipe: agent,
//!     live_world_guests: 1,
//!     replay_world_guests: 1,
//!     world_recipe: world,
//!     agent_templated: false,
//! };
//! let service = |name: &str, quota_us, memory_mib, pids, nofile, disk| Reservation {
//!     cgroup: format!("/openswarm-services/{name}"),
//!     cpu: rate(quota_us),
//!     memory_bytes: memory_mib * MIB,
//!     pids,
//!     nofile,
//!     fd_topology: FdTopology::PidsTimesNofile,
//!     disk,
//! };
//! let files = |mib| DiskEnforcement::BoundedFiles(vec![file("log", mib)]);
//! let services = ServiceHeadroom {
//!     edge: service("edge", 100_000, 1024, 128, 4096, files(256)),
//!     world: service("world", 100_000, 1024, 128, 1024, files(256)),
//!     gateway: service("gateway", 100_000, 1024, 128, 4096, files(256)),
//!     witness: service(
//!         "witness",
//!         50_000,
//!         1024,
//!         64,
//!         1024,
//!         DiskEnforcement::ProjectQuota { bytes: 4096 * MIB },
//!     ),
//!     coordinator: service("coordinator", 50_000, 512, 64, 1024, files(64)),
//!     observer: service("observer", 50_000, 512, 64, 1024, files(256)),
//!     helper: service("helper", 50_000, 512, 256, 8192, files(64)),
//! };
//! let kernel = KernelHeadroom {
//!     cpu: rate(100_000),
//!     memory_bytes: 4096 * MIB,
//!     pids: 1024,
//!     fds: 65_536,
//!     disk_bytes: 1024 * MIB,
//! };
//!
//! let admitted = plan(&host, &policy, &manifest, &services, &kernel).unwrap();
//! assert_eq!(admitted.totals.cpu, Ratio::from_int(32));
//! assert_eq!(admitted.budgets.cpu, Ratio::from_int(32));
//! assert_eq!(admitted.totals.memory_bytes, 75_264 * MIB);
//! assert_eq!(admitted.totals.pids, 5_184);
//! assert_eq!(admitted.totals.fds, 3_552_256);
//! assert_eq!(admitted.totals.disk_bytes, 13_416 * MIB);
//! assert_eq!(admitted.agent_limits.cpu_max_line(), "50000 100000");
//! assert_eq!(admitted.agent_limits.memory_max_bytes, 1280 * MIB);
//! assert_eq!(admitted.agent_limits.expected_readback.memory_max, "1342177280");
//! assert!(admitted.agent_limits.expected_readback.seccomp_filter_required);
//! assert_eq!(admitted.world_limits.cpu_max_line(), "50000 100000");
//! assert_eq!(admitted.world_limits.memory_max_bytes, 768 * MIB);
//! assert!(matches!(
//!     admitted.mitigation,
//!     MitigationOutcome::Development { security_acceptance: false, .. }
//! ));
//!
//! // 7 CPUs of fixed cost (two world guests, services, kernel) plus half a CPU per agent:
//! // the 51st agent crosses 32.
//! let more = WorkloadManifest { agents: 51, ..manifest };
//! assert_eq!(
//!     plan(&host, &policy, &more, &services, &kernel).unwrap_err(),
//!     AdmissionError::CapExceeded {
//!         cap: Cap::Cpu,
//!         required: Ratio::new(65, 2).unwrap(),
//!         available: Ratio::from_int(32),
//!     }
//! );
//! ```
#![warn(missing_docs)]

pub mod error;
pub mod host;
pub mod manifest;
pub mod pit;
pub mod plan;
pub mod proc;
pub mod ratio;
pub mod readback;

pub use error::{
    AdmissionError, Cap, Fact, Quantity, ReadbackField, RecipeFault, Residue, Subject,
};
pub use host::{
    AncestorLimits, CpuMax, HostFacts, HostProfile, Limit, MitigationMode, MitigationState,
    PhysicalAttestation, SiblingReservation, Smt, Topology,
};
pub use manifest::{
    BoundedFile, DiskEnforcement, FdTopology, GuestDisk, GuestRecipe, KernelHeadroom, Policy,
    ProcessBound, Reservation, RootDrive, Scratch, ServiceHeadroom, WorkloadManifest,
    CPU_PERIOD_US, MIN_GUEST_MEMORY_BYTES, MIN_QUOTA_US, SNAPSHOT_MEMORY, SNAPSHOT_STATE,
    SNAPSHOT_STATE_BYTES, TEMPLATE_STORE,
};
pub use pit::{attribute_pit, KernelTask, PitPlacement};
pub use plan::{
    cpus, plan, AdmittedPlan, Amounts, AttributionScope, CgroupLimits, Counts, ExpectedReadback,
    MitigationOutcome, PhysicalTopology, VmmProfile, REQUIRED_CONTROLLERS,
};
pub use ratio::{CpuRate, Ratio};
pub use readback::{
    limits_for, validate_start_readback, validate_stop_readback, CgroupReadback, GuestRole,
    PitReadback, Presence, Seccomp, StartReadback, StopReadback, VmmReadback,
};
