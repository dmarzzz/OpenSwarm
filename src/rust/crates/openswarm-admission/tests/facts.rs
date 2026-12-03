//! Missing facts, inconsistent facts, overflow and unsupported enforcement all refuse.

mod common;

use std::collections::BTreeMap;

use common::{host, host_facts, kernel, manifest, policy, services};
use openswarm_admission::{
    plan,
    proc::{AncestorText, ProcSources},
    AdmissionError, CpuRate, DiskEnforcement, Fact, FdTopology, GuestDisk, GuestRecipe, HostFacts,
    HostProfile, KernelHeadroom, MitigationOutcome, PhysicalTopology, ProcessBound, Quantity,
    RecipeFault, Reservation, RootDrive, Scratch, ServiceHeadroom, SiblingReservation, Smt,
    Subject, Topology, WorkloadManifest,
};

/// One change to the example facts.
type Change = Box<dyn Fn(&mut HostFacts)>;

#[test]
fn every_missing_fact_refuses_by_name() {
    let cases: Vec<(Fact, Change)> = vec![
        (Fact::PhysicalCores, Box::new(|f| f.physical_cores = None)),
        (Fact::Smt, Box::new(|f| f.smt = None)),
        (Fact::Topology, Box::new(|f| f.topology = None)),
        (Fact::OnlineCpus, Box::new(|f| f.online_cpus = None)),
        (Fact::CpusetEffectiveCpus, Box::new(|f| f.cpuset_effective_cpus = None)),
        (Fact::Ancestors, Box::new(|f| f.ancestors = None)),
        (Fact::SiblingCpuReservations, Box::new(|f| f.sibling_cpu_reservations = None)),
        (Fact::MemTotal, Box::new(|f| f.mem_total_bytes = None)),
        (Fact::RunRootFree, Box::new(|f| f.run_root_free_bytes = None)),
        (Fact::NrOpen, Box::new(|f| f.nr_open = None)),
        (Fact::FileMax, Box::new(|f| f.file_max = None)),
        (Fact::PidMax, Box::new(|f| f.pid_max = None)),
        (Fact::ThreadsMax, Box::new(|f| f.threads_max = None)),
        (Fact::TasksInUse, Box::new(|f| f.tasks_in_use = None)),
        (Fact::KernelRelease, Box::new(|f| f.kernel_release = None)),
        (Fact::Mitigation, Box::new(|f| f.mitigation = None)),
    ];
    for (fact, clear) in cases {
        let mut facts = host_facts();
        clear(&mut facts);
        assert_eq!(
            HostProfile::from_facts(facts).unwrap_err(),
            AdmissionError::MissingFact { fact },
            "{fact}"
        );
    }
}

#[test]
fn inconsistent_facts_refuse() {
    let cases: Vec<(Fact, Change)> = vec![
        (Fact::PhysicalCores, Box::new(|f| f.physical_cores = Some(0))),
        (Fact::OnlineCpus, Box::new(|f| f.online_cpus = Some(8))),
        (
            Fact::Smt,
            Box::new(|f| {
                f.topology = Some(Topology::HostAttested);
                f.online_cpus = Some(16);
            }),
        ),
        (Fact::CpusetEffectiveCpus, Box::new(|f| f.cpuset_effective_cpus = Some(33))),
        (Fact::CpusetEffectiveCpus, Box::new(|f| f.cpuset_effective_cpus = Some(0))),
        (Fact::MemTotal, Box::new(|f| f.mem_total_bytes = Some(0))),
        (Fact::NrOpen, Box::new(|f| f.nr_open = Some(0))),
        (Fact::FileMax, Box::new(|f| f.file_max = Some(0))),
        (Fact::PidMax, Box::new(|f| f.pid_max = Some(1))),
        (Fact::ThreadsMax, Box::new(|f| f.threads_max = Some(0))),
        (Fact::TasksInUse, Box::new(|f| f.tasks_in_use = Some(5_000_000))),
        (Fact::KernelRelease, Box::new(|f| f.kernel_release = Some("  ".into()))),
        (Fact::Ancestors, Box::new(|f| f.ancestors.as_mut().unwrap()[0].cpu_max.period_us = 0)),
        (
            Fact::Ancestors,
            Box::new(|f| f.ancestors.as_mut().unwrap()[0].path = "firecracker".into()),
        ),
        (
            Fact::SiblingCpuReservations,
            Box::new(|f| {
                f.sibling_cpu_reservations = Some(vec![SiblingReservation {
                    cgroup: "/x".into(),
                    cpu: CpuRate { quota_us: 1, period_us: 0 },
                }]);
            }),
        ),
        (
            Fact::SiblingCpuReservations,
            Box::new(|f| {
                f.sibling_cpu_reservations = Some(vec![SiblingReservation {
                    cgroup: "x".into(),
                    cpu: CpuRate { quota_us: 1, period_us: 1 },
                }]);
            }),
        ),
        (
            Fact::Mitigation,
            Box::new(|f| {
                f.mitigation.as_mut().unwrap().kernel_vulnerabilities =
                    BTreeMap::from([(String::new(), "x".to_string())]);
            }),
        ),
    ];
    for (fact, change) in cases {
        let mut facts = host_facts();
        change(&mut facts);
        match HostProfile::from_facts(facts) {
            Err(AdmissionError::InconsistentFact { fact: got, .. }) => assert_eq!(got, fact),
            other => panic!("{fact}: expected an inconsistent-fact refusal, got {other:?}"),
        }
    }
}

#[test]
fn development_records_guest_visible_topology_as_unknown_instead_of_relabelling_smt() {
    // Virtual CPUs showing one thread per core are not evidence that SMT is off: in the
    // development profile the facts are accepted and the plan says the topology is unknown.
    let host = HostProfile::from_facts(HostFacts {
        physical_cores: Some(32),
        smt: Some(Smt::Disabled),
        ..host_facts()
    })
    .unwrap();
    let admitted = plan(&host, &policy(), &manifest(), &services(), &kernel()).unwrap();
    assert!(matches!(
        admitted.mitigation,
        MitigationOutcome::Development {
            security_acceptance: false,
            physical_topology: PhysicalTopology::Unknown,
            ..
        }
    ));
    // The same facts with a host attestation claim are checked for self-consistency.
    let claimed = HostFacts {
        physical_cores: Some(16),
        smt: Some(Smt::Disabled),
        topology: Some(Topology::HostAttested),
        ..host_facts()
    };
    assert!(matches!(
        HostProfile::from_facts(claimed).unwrap_err(),
        AdmissionError::InconsistentFact { fact: Fact::Smt, .. }
    ));
}

#[test]
fn sibling_reservations_above_the_ceiling_refuse_as_inconsistent() {
    let host = HostProfile::from_facts(HostFacts {
        sibling_cpu_reservations: Some(vec![SiblingReservation {
            cgroup: "/system.slice".into(),
            cpu: openswarm_admission::cpus(40).unwrap(),
        }]),
        ..host_facts()
    })
    .unwrap();
    match plan(&host, &policy(), &manifest(), &services(), &kernel()) {
        Err(AdmissionError::InconsistentFact { fact: Fact::SiblingCpuReservations, .. }) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(
        openswarm_admission::cpus(u64::MAX),
        None,
        "a count that does not fit is not saturated"
    );
}

#[test]
fn overflow_refuses_rather_than_wrapping() {
    let max_memory = GuestRecipe {
        guest_memory_bytes: u64::MAX - (u64::MAX % (1 << 20)),
        ..common::agent_recipe()
    };
    let m = WorkloadManifest { agent_recipe: max_memory, ..manifest() };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap_err(),
        AdmissionError::Overflow { quantity: Quantity::Memory }
    );

    let max_pids = GuestRecipe { pids: u64::MAX, ..common::agent_recipe() };
    let m = WorkloadManifest { agent_recipe: max_pids, ..manifest() };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap_err(),
        AdmissionError::Overflow { quantity: Quantity::Pids }
    );

    let max_fds = Reservation {
        pids: u64::MAX,
        nofile: 2,
        fd_topology: FdTopology::PidsTimesNofile,
        ..common::service("helper", 50_000, 1, 1, 1, common::files(1))
    };
    let s = ServiceHeadroom { helper: max_fds, ..services() };
    assert_eq!(
        plan(&host(), &policy(), &manifest(), &s, &kernel()).unwrap_err(),
        AdmissionError::Overflow { quantity: Quantity::Fds }
    );

    let max_disk = KernelHeadroom { disk_bytes: u64::MAX, ..kernel() };
    assert_eq!(
        plan(&host(), &policy(), &manifest(), &services(), &max_disk).unwrap_err(),
        AdmissionError::Overflow { quantity: Quantity::Disk }
    );

    let max_image = GuestDisk {
        root_drive: RootDrive::ReadOnlyCopy { image_bytes: u64::MAX },
        ..common::agent_recipe().disk
    };
    let m = WorkloadManifest {
        agent_recipe: GuestRecipe { disk: max_image, ..common::agent_recipe() },
        ..manifest()
    };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap_err(),
        AdmissionError::Overflow { quantity: Quantity::Disk }
    );
}

#[test]
fn recipe_bounds_refuse_by_name() {
    let base = common::agent_recipe();
    let cases = [
        (GuestRecipe { vcpus: 0, ..base.clone() }, RecipeFault::VcpusOutOfRange),
        (GuestRecipe { vcpus: 33, ..base.clone() }, RecipeFault::VcpusOutOfRange),
        (GuestRecipe { cpu: common::rate(999), ..base.clone() }, RecipeFault::QuotaBelowMinimum),
        (
            GuestRecipe { cpu: CpuRate { quota_us: 1000, period_us: 999 }, ..base.clone() },
            RecipeFault::PeriodOutOfRange,
        ),
        (
            GuestRecipe { guest_memory_bytes: (128 << 20) - 1, ..base.clone() },
            RecipeFault::GuestMemoryBelowMinimum,
        ),
        (
            GuestRecipe { guest_memory_bytes: (512 << 20) + 1, ..base.clone() },
            RecipeFault::GuestMemoryNotMibAligned,
        ),
        (GuestRecipe { vmm_overhead_bytes: 0, ..base.clone() }, RecipeFault::ZeroVmmOverhead),
        (GuestRecipe { pids: 2, ..base.clone() }, RecipeFault::PidsBelowVcpus),
        (GuestRecipe { nofile: 0, ..base.clone() }, RecipeFault::ZeroNofile),
        (GuestRecipe { nofile: 1_048_577, ..base.clone() }, RecipeFault::NofileAboveNrOpen),
        (
            GuestRecipe {
                fd_topology: FdTopology::Processes { count: 65, bound: ProcessBound::TasksMax },
                ..base.clone()
            },
            RecipeFault::FdProcessesOutOfRange,
        ),
        (
            GuestRecipe {
                fd_topology: FdTopology::Processes {
                    count: 0,
                    bound: ProcessBound::SeccompFilterDeniesProcessCreation,
                },
                ..base.clone()
            },
            RecipeFault::FdProcessesOutOfRange,
        ),
        (
            GuestRecipe {
                disk: GuestDisk { host_files: vec![common::file("", 1)], ..base.disk.clone() },
                ..base
            },
            RecipeFault::EmptyFileName,
        ),
    ];
    for (recipe, fault) in cases {
        let m = WorkloadManifest { agent_recipe: recipe, ..manifest() };
        assert_eq!(
            plan(&host(), &policy(), &m, &services(), &kernel()).unwrap_err(),
            AdmissionError::InvalidRecipe { subject: Subject::Agent, fault },
            "{fault}"
        );
    }
    let m = WorkloadManifest { agents: 0, ..manifest() };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap_err(),
        AdmissionError::EmptyWorkload
    );
}

#[test]
fn unknown_enforcement_refuses() {
    let writable = GuestRecipe {
        disk: GuestDisk { root_drive: RootDrive::Writable, ..common::agent_recipe().disk },
        ..common::agent_recipe()
    };
    let m = WorkloadManifest { agent_recipe: writable, ..manifest() };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap_err(),
        AdmissionError::UnsupportedEnforcement {
            subject: Subject::Agent,
            mechanism: "writable root drive".into()
        }
    );

    let scratch = GuestRecipe {
        disk: GuestDisk { scratch: Scratch::Unenforced, ..common::world_recipe().disk },
        ..common::world_recipe()
    };
    let m = WorkloadManifest { world_recipe: scratch, ..manifest() };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap_err(),
        AdmissionError::UnsupportedEnforcement {
            subject: Subject::World,
            mechanism: "unenforced scratch".into()
        }
    );

    let s = ServiceHeadroom {
        witness: Reservation { disk: DiskEnforcement::Unenforced, ..services().witness },
        ..services()
    };
    assert_eq!(
        plan(&host(), &policy(), &manifest(), &s, &kernel()).unwrap_err(),
        AdmissionError::UnsupportedEnforcement {
            subject: Subject::Witness,
            mechanism: "unenforced service disk".into()
        }
    );

    // A host scratch file is a known mechanism and is charged.
    let host_scratch = GuestRecipe {
        disk: GuestDisk {
            scratch: Scratch::HostFile { bytes: 10 << 20 },
            ..common::agent_recipe().disk
        },
        ..common::agent_recipe()
    };
    let m = WorkloadManifest { agent_recipe: host_scratch, ..manifest() };
    let admitted = plan(&host(), &policy(), &m, &services(), &kernel()).unwrap();
    assert_eq!(admitted.agent_limits.host_disk_bytes, 140 << 20);
    assert_eq!(admitted.totals.disk_bytes, (13_416 + 50 * 10) << 20);
}

fn cpuinfo(cores: u32, threads_per_core: u32) -> String {
    let mut s = String::new();
    let mut processor = 0;
    for core in 0..cores {
        for _ in 0..threads_per_core {
            s.push_str(&format!(
                "processor\t: {processor}\nphysical id\t: 0\ncore id\t: {core}\nflags\t: fpu\n\n"
            ));
            processor += 1;
        }
    }
    s
}

fn sources(cpuinfo: &str) -> ProcSources<'_> {
    ProcSources {
        cpuinfo: Some(cpuinfo),
        smt_control: Some("on\n"),
        online: Some("0-31\n"),
        cpuset_effective: Some("0-15,16-31\n"),
        ancestors: Some(vec![AncestorText {
            path: "/firecracker",
            cpu_max: Some("max 100000\n"),
            memory_max: Some("max\n"),
            pids_max: Some("max\n"),
        }]),
        sibling_cpu_reservations: Some(vec![]),
        meminfo: Some("MemTotal:       134217728 kB\nMemFree:        1 kB\nMemAvailable:   2 kB\n"),
        run_root_free_bytes: Some(200 << 30),
        nr_open: Some("1048576\n"),
        file_max: Some("8388608\n"),
        pid_max: Some("4194304\n"),
        threads_max: Some("1031486\n"),
        loadavg: Some("0.52 0.58 0.59 3/1200 12345\n"),
        osrelease: Some("6.8.0-142-generic\n"),
        vulnerabilities: Some(common::vulnerabilities()),
        topology: Some(Topology::GuestVisible),
        mitigation_mode: Some(openswarm_admission::MitigationMode::Development),
        physical_attested: Some(Default::default()),
    }
}

#[test]
fn from_proc_parses_provided_text_into_the_example_host() {
    let text = cpuinfo(16, 2);
    let host = HostProfile::from_proc(&sources(&text)).unwrap();
    assert_eq!(host, common::host());
    assert_eq!(
        plan(&host, &policy(), &manifest(), &services(), &kernel()).unwrap().totals.cpu,
        openswarm_admission::Ratio::from_int(32)
    );
}

#[test]
fn from_proc_fails_closed_on_missing_or_malformed_text() {
    let text = cpuinfo(16, 2);
    let base = sources(&text);

    let no_cpuinfo = ProcSources { cpuinfo: None, ..base.clone() };
    assert_eq!(
        HostProfile::from_proc(&no_cpuinfo).unwrap_err(),
        AdmissionError::MissingFact { fact: Fact::PhysicalCores }
    );

    // An ARM-style cpuinfo without core ids gives no physical core count: missing, never guessed.
    let no_topology = "processor\t: 0\nBogoMIPS\t: 48.00\n\nprocessor\t: 1\nBogoMIPS\t: 48.00\n\n";
    let arm = ProcSources { cpuinfo: Some(no_topology), ..base.clone() };
    assert_eq!(
        HostProfile::from_proc(&arm).unwrap_err(),
        AdmissionError::MissingFact { fact: Fact::PhysicalCores }
    );

    let no_loadavg = ProcSources { loadavg: None, ..base.clone() };
    assert_eq!(
        HostProfile::from_proc(&no_loadavg).unwrap_err(),
        AdmissionError::MissingFact { fact: Fact::TasksInUse }
    );

    let no_ancestor_file = ProcSources {
        ancestors: Some(vec![AncestorText {
            path: "/firecracker",
            cpu_max: None,
            memory_max: Some("max"),
            pids_max: Some("max"),
        }]),
        ..base.clone()
    };
    assert_eq!(
        HostProfile::from_proc(&no_ancestor_file).unwrap_err(),
        AdmissionError::MissingFact { fact: Fact::Ancestors }
    );

    let no_attestation = ProcSources { physical_attested: None, ..base.clone() };
    assert_eq!(
        HostProfile::from_proc(&no_attestation).unwrap_err(),
        AdmissionError::MissingFact { fact: Fact::Mitigation }
    );

    let bad_meminfo = ProcSources { meminfo: Some("MemTotal: lots\n"), ..base.clone() };
    assert!(matches!(
        HostProfile::from_proc(&bad_meminfo).unwrap_err(),
        AdmissionError::InconsistentFact { fact: Fact::MemTotal, .. }
    ));

    let bad_cpu_max = ProcSources {
        ancestors: Some(vec![AncestorText {
            path: "/firecracker",
            cpu_max: Some("max\n"),
            memory_max: Some("max"),
            pids_max: Some("max"),
        }]),
        ..base.clone()
    };
    assert!(matches!(
        HostProfile::from_proc(&bad_cpu_max).unwrap_err(),
        AdmissionError::InconsistentFact { fact: Fact::Ancestors, .. }
    ));

    let bad_smt = ProcSources { smt_control: Some("maybe\n"), ..base.clone() };
    assert!(matches!(
        HostProfile::from_proc(&bad_smt).unwrap_err(),
        AdmissionError::InconsistentFact { fact: Fact::Smt, .. }
    ));

    let bad_list = ProcSources { online: Some("31-0\n"), ..base.clone() };
    assert!(matches!(
        HostProfile::from_proc(&bad_list).unwrap_err(),
        AdmissionError::InconsistentFact { fact: Fact::OnlineCpus, .. }
    ));

    let huge = "x".repeat((64 << 10) + 1);
    let oversized = ProcSources { osrelease: Some(&huge), ..base };
    assert!(matches!(
        HostProfile::from_proc(&oversized).unwrap_err(),
        AdmissionError::InconsistentFact { fact: Fact::KernelRelease, .. }
    ));
}
