//! The worked example from `src/docs/RUST_ADMISSION.md` as a fixture.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use openswarm_admission::{
    AncestorLimits, BoundedFile, CpuMax, CpuRate, DiskEnforcement, FdTopology, GuestDisk,
    GuestRecipe, HostFacts, HostProfile, KernelHeadroom, Limit, MitigationMode, MitigationState,
    PhysicalAttestation, Policy, ProcessBound, Reservation, RootDrive, Scratch, ServiceHeadroom,
    Smt, Topology, WorkloadManifest,
};

pub const MIB: u64 = 1 << 20;
pub const KERNEL: &str = "6.8.0-142-generic";
/// The initial read-only image size charged per guest (copy or reflink, never a hard link).
pub const IMAGE_MIB: u64 = 64;

pub fn rate(quota_us: u64) -> CpuRate {
    CpuRate { quota_us, period_us: 100_000 }
}

pub fn file(name: &str, mib: u64) -> BoundedFile {
    BoundedFile { name: name.to_string(), cap_bytes: mib * MIB }
}

pub fn one_process() -> FdTopology {
    FdTopology::Processes { count: 1, bound: ProcessBound::SeccompFilterDeniesProcessCreation }
}

pub fn ancestor() -> AncestorLimits {
    AncestorLimits {
        path: "/firecracker".into(),
        cpu_max: CpuMax { quota: Limit::Max, period_us: 100_000 },
        memory_max: Limit::Max,
        pids_max: Limit::Max,
    }
}

pub fn vulnerabilities() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("spectre_v2".to_string(), "Mitigation: Enhanced / Automatic IBRS".to_string()),
        (
            "mmio_stale_data".to_string(),
            "Vulnerable: Clear CPU buffers attempted, no microcode".to_string(),
        ),
    ])
}

pub fn clean_vulnerabilities() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("spectre_v2".to_string(), "Mitigation: Enhanced / Automatic IBRS".to_string()),
        ("mmio_stale_data".to_string(), "Not affected".to_string()),
        ("l1tf".to_string(), "KVM: Mitigation: VMX disabled".to_string()),
    ])
}

/// Every fact of the example host, all present.
pub fn host_facts() -> HostFacts {
    HostFacts {
        physical_cores: Some(16),
        smt: Some(Smt::Enabled),
        topology: Some(Topology::GuestVisible),
        online_cpus: Some(32),
        cpuset_effective_cpus: Some(32),
        ancestors: Some(vec![ancestor()]),
        sibling_cpu_reservations: Some(vec![]),
        mem_total_bytes: Some(128 << 30),
        run_root_free_bytes: Some(200 << 30),
        nr_open: Some(1_048_576),
        file_max: Some(8_388_608),
        pid_max: Some(4_194_304),
        threads_max: Some(1_031_486),
        tasks_in_use: Some(1_200),
        kernel_release: Some(KERNEL.into()),
        mitigation: Some(MitigationState {
            mode: MitigationMode::Development,
            kernel_vulnerabilities: vulnerabilities(),
            physical_attested: BTreeSet::new(),
        }),
    }
}

pub fn host() -> HostProfile {
    HostProfile::from_facts(host_facts()).unwrap()
}

/// The same host as a 32-core, SMT-off, attested production box.
pub fn production_host_facts() -> HostFacts {
    HostFacts {
        physical_cores: Some(32),
        smt: Some(Smt::Disabled),
        topology: Some(Topology::HostAttested),
        mitigation: Some(MitigationState {
            mode: MitigationMode::Production,
            kernel_vulnerabilities: clean_vulnerabilities(),
            physical_attested: PhysicalAttestation::ALL.into_iter().collect(),
        }),
        ..host_facts()
    }
}

pub fn policy() -> Policy {
    Policy { reviewed_kernel_releases: BTreeSet::from([KERNEL.to_string()]), cpu_overcommit: 1 }
}

pub fn guest_disk(output_mib: u64) -> GuestDisk {
    GuestDisk {
        root_drive: RootDrive::ReadOnlyCopy { image_bytes: IMAGE_MIB * MIB },
        scratch: Scratch::GuestTmpfsBoundedByVm,
        host_files: vec![file("console", 1), file("facts", 1), file("output", output_mib)],
    }
}

pub fn agent_recipe() -> GuestRecipe {
    GuestRecipe {
        vcpus: 1,
        cpu: rate(50_000),
        guest_memory_bytes: 1024 * MIB,
        vmm_overhead_bytes: 256 * MIB,
        pids: 64,
        nofile: 256,
        fd_topology: one_process(),
        disk: guest_disk(64),
    }
}

pub fn world_recipe() -> GuestRecipe {
    GuestRecipe { guest_memory_bytes: 512 * MIB, disk: guest_disk(256), ..agent_recipe() }
}

pub fn manifest() -> WorkloadManifest {
    WorkloadManifest {
        agents: 50,
        agent_recipe: agent_recipe(),
        live_world_guests: 1,
        replay_world_guests: 1,
        world_recipe: world_recipe(),
        agent_templated: false,
    }
}

pub fn service(
    name: &str,
    quota_us: u64,
    memory_mib: u64,
    pids: u64,
    nofile: u64,
    disk: DiskEnforcement,
) -> Reservation {
    Reservation {
        cgroup: format!("/openswarm-services/{name}"),
        cpu: rate(quota_us),
        memory_bytes: memory_mib * MIB,
        pids,
        nofile,
        fd_topology: FdTopology::PidsTimesNofile,
        disk,
    }
}

pub fn files(mib: u64) -> DiskEnforcement {
    DiskEnforcement::BoundedFiles(vec![file("log", mib)])
}

pub fn services() -> ServiceHeadroom {
    ServiceHeadroom {
        edge: service("edge", 100_000, 1024, 128, 4096, files(256)),
        world: service("world", 100_000, 1024, 128, 1024, files(256)),
        gateway: service("gateway", 100_000, 1024, 128, 4096, files(256)),
        witness: service(
            "witness",
            50_000,
            1024,
            64,
            1024,
            DiskEnforcement::ProjectQuota { bytes: 4096 * MIB },
        ),
        coordinator: service("coordinator", 50_000, 512, 64, 1024, files(64)),
        observer: service("observer", 50_000, 512, 64, 1024, files(256)),
        helper: service("helper", 50_000, 512, 256, 8192, files(64)),
    }
}

pub fn kernel() -> KernelHeadroom {
    KernelHeadroom {
        cpu: rate(100_000),
        memory_bytes: 4096 * MIB,
        pids: 1024,
        fds: 65_536,
        disk_bytes: 1024 * MIB,
    }
}
