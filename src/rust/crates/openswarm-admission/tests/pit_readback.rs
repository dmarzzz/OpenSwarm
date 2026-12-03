//! PIT ambiguity refuses without a placement; readback mismatch and unknowns refuse; the
//! serializable seam has fixed names.

mod common;

use std::collections::BTreeSet;

use common::{host, kernel, manifest, policy, services};
use openswarm_admission::{
    attribute_pit, plan, validate_start_readback, validate_stop_readback, AdmissionError,
    CgroupReadback, GuestRole, KernelTask, PitReadback, Presence, ReadbackField, Residue, Seccomp,
    StartReadback, StopReadback, VmmReadback,
};

const JAIL: &str = "0::/firecracker/os-run-agent-1";

fn pit(pid: u32, start_time: u64) -> KernelTask {
    KernelTask {
        pid,
        start_time,
        name: "kvm-pit/1".into(),
        cgroup: "0::/".into(),
        kernel_thread: true,
    }
}

#[test]
fn exactly_one_new_root_pit_task_is_placed() {
    let before = BTreeSet::from([pit(100, 1), pit(200, 2)]);
    let after = BTreeSet::from([pit(100, 1), pit(200, 2), pit(300, 3)]);
    assert_eq!(attribute_pit(&before, &after).unwrap().task, pit(300, 3));
}

#[test]
fn two_new_tasks_are_ambiguous_and_nothing_is_placed() {
    let before = BTreeSet::from([pit(100, 1)]);
    let after = BTreeSet::from([pit(100, 1), pit(300, 3), pit(301, 3)]);
    let err = attribute_pit(&before, &after).unwrap_err();
    assert_eq!(err, AdmissionError::PitAmbiguous { candidates: 2 });
    assert_eq!(err.to_string(), "ambiguous PIT ownership: 2 new kernel tasks");
    // An unrelated supervisor's helper that vanished does not reduce the count of new ones.
    let after = BTreeSet::from([pit(300, 3), pit(301, 3), pit(302, 3)]);
    assert_eq!(
        attribute_pit(&before, &after).unwrap_err(),
        AdmissionError::PitAmbiguous { candidates: 3 }
    );
}

#[test]
fn zero_new_tasks_is_missing_and_a_reused_pid_is_a_new_task() {
    let before = BTreeSet::from([pit(100, 1)]);
    assert_eq!(attribute_pit(&before, &before).unwrap_err(), AdmissionError::PitMissing);
    assert_eq!(attribute_pit(&before, &BTreeSet::new()).unwrap_err(), AdmissionError::PitMissing);
    // Same pid, later start time: the kernel reused the number; this is one new task.
    let reused = BTreeSet::from([pit(100, 9)]);
    assert_eq!(attribute_pit(&before, &reused).unwrap().task, pit(100, 9));
}

#[test]
fn a_candidate_that_is_not_a_root_kernel_pit_thread_is_refused() {
    let before = BTreeSet::new();
    let userspace = KernelTask { kernel_thread: false, ..pit(5, 1) };
    assert_eq!(
        attribute_pit(&before, &BTreeSet::from([userspace])).unwrap_err(),
        AdmissionError::PitNotRootKernelTask { pid: 5 }
    );
    let wrong_name = KernelTask { name: "kworker/0:1".into(), ..pit(6, 1) };
    assert_eq!(
        attribute_pit(&before, &BTreeSet::from([wrong_name])).unwrap_err(),
        AdmissionError::PitNotRootKernelTask { pid: 6 }
    );
    let placed_elsewhere = KernelTask { cgroup: "0::/firecracker/other".into(), ..pit(7, 1) };
    assert_eq!(
        attribute_pit(&before, &BTreeSet::from([placed_elsewhere])).unwrap_err(),
        AdmissionError::PitNotRootKernelTask { pid: 7 }
    );
}

const PIT_PID: u32 = 77;
const PIT_START: u64 = 123_456;

fn identified_pit() -> KernelTask {
    pit(PIT_PID, PIT_START)
}

fn good_start() -> StartReadback {
    StartReadback {
        cgroup: CgroupReadback {
            controllers: Some(["cpu", "memory", "pids", "cpuset"].map(String::from).into()),
            path: Some(JAIL.into()),
            cpu_max: Some("50000 100000".into()),
            memory_max: Some((1280u64 << 20).to_string()),
            memory_swap_max: Some("0".into()),
            memory_oom_group: Some("1".into()),
            pids_max: Some("64".into()),
            procs: Some(vec![4242, PIT_PID]),
        },
        vmm: VmmReadback {
            pid: 4242,
            vcpu_count: Some(1),
            mem_size_mib: Some(1024),
            smt: Some(false),
            nofile: Some(256),
            seccomp: Some(Seccomp::Filter),
        },
        pit: Some(PitReadback { pid: PIT_PID, start_time: PIT_START, cgroup: Some(JAIL.into()) }),
    }
}

fn validate(
    plan: &openswarm_admission::AdmittedPlan,
    role: GuestRole,
    rb: &StartReadback,
) -> Result<(), AdmissionError> {
    validate_start_readback(plan, role, JAIL, Some(&identified_pit()), rb)
}

#[test]
fn start_readback_matching_the_plan_passes() {
    let admitted = plan(&host(), &policy(), &manifest(), &services(), &kernel()).unwrap();
    validate(&admitted, GuestRole::Agent, &good_start()).unwrap();
    // Order in cgroup.procs does not matter; membership does.
    let reordered = StartReadback {
        cgroup: CgroupReadback { procs: Some(vec![PIT_PID, 4242]), ..good_start().cgroup },
        ..good_start()
    };
    validate(&admitted, GuestRole::Agent, &reordered).unwrap();

    let world = StartReadback {
        cgroup: CgroupReadback {
            memory_max: Some((768u64 << 20).to_string()),
            ..good_start().cgroup
        },
        vmm: VmmReadback { mem_size_mib: Some(512), ..good_start().vmm },
        ..good_start()
    };
    validate(&admitted, GuestRole::World, &world).unwrap();
}

#[test]
fn the_jail_holds_exactly_the_vmm_and_the_identified_pit() {
    let admitted = plan(&host(), &policy(), &manifest(), &services(), &kernel()).unwrap();
    let base = good_start();
    let mismatch = |field, expected: &str, actual: &str| AdmissionError::ReadbackMismatch {
        field,
        expected: expected.into(),
        actual: actual.into(),
    };
    let with_procs = |procs: Vec<u32>| StartReadback {
        cgroup: CgroupReadback { procs: Some(procs), ..base.cgroup.clone() },
        ..base.clone()
    };
    let with_pit = |pit: PitReadback| StartReadback { pit: Some(pit), ..base.clone() };
    let pit = base.pit.clone().unwrap();

    // The VMM alone is not enough once a PIT was identified; any extra pid refuses.
    assert_eq!(
        validate(&admitted, GuestRole::Agent, &with_procs(vec![4242])).unwrap_err(),
        mismatch(ReadbackField::CgroupProcs, "[77, 4242]", "[4242]")
    );
    assert_eq!(
        validate(&admitted, GuestRole::Agent, &with_procs(vec![4242, PIT_PID, 9])).unwrap_err(),
        mismatch(ReadbackField::CgroupProcs, "[77, 4242]", "[9, 77, 4242]")
    );
    assert_eq!(
        validate(&admitted, GuestRole::Agent, &with_procs(vec![PIT_PID])).unwrap_err(),
        mismatch(ReadbackField::CgroupProcs, "[77, 4242]", "[77]")
    );

    // The PIT read back must be the identified task: same pid and the same starttime.
    assert_eq!(
        validate(
            &admitted,
            GuestRole::Agent,
            &with_pit(PitReadback { start_time: PIT_START + 1, ..pit.clone() })
        )
        .unwrap_err(),
        mismatch(ReadbackField::PitHelper, "pid 77 starttime 123456", "pid 77 starttime 123457")
    );
    assert_eq!(
        validate(&admitted, GuestRole::Agent, &with_pit(PitReadback { pid: 78, ..pit.clone() }))
            .unwrap_err(),
        mismatch(ReadbackField::PitHelper, "pid 77 starttime 123456", "pid 78 starttime 123456")
    );
    assert!(matches!(
        validate(&admitted, GuestRole::Agent, &with_pit(PitReadback { pid: 4242, ..pit.clone() }))
            .unwrap_err(),
        AdmissionError::ReadbackMismatch { field: ReadbackField::PitHelper, .. }
    ));
    assert_eq!(
        validate(
            &admitted,
            GuestRole::Agent,
            &with_pit(PitReadback { cgroup: Some("0::/".into()), ..pit })
        )
        .unwrap_err(),
        mismatch(ReadbackField::PitHelperCgroup, JAIL, "0::/")
    );
    assert_eq!(
        validate(&admitted, GuestRole::Agent, &with_pit(PitReadback { cgroup: None, ..pit }))
            .unwrap_err(),
        AdmissionError::ReadbackIncomplete { field: ReadbackField::PitHelperCgroup }
    );
    assert_eq!(
        validate(&admitted, GuestRole::Agent, &StartReadback { pit: None, ..base.clone() })
            .unwrap_err(),
        AdmissionError::ReadbackIncomplete { field: ReadbackField::PitHelper }
    );

    // A profile that places no PIT: procs is exactly the VMM and a PIT read back is a mismatch.
    let vmm_only = StartReadback { pit: None, ..with_procs(vec![4242]) };
    validate_start_readback(&admitted, GuestRole::Agent, JAIL, None, &vmm_only).unwrap();
    assert_eq!(
        validate_start_readback(&admitted, GuestRole::Agent, JAIL, None, &base).unwrap_err(),
        mismatch(ReadbackField::PitHelper, "none", "pid 77 starttime 123456")
    );
    assert_eq!(
        validate_start_readback(
            &admitted,
            GuestRole::Agent,
            JAIL,
            None,
            &StartReadback { pit: None, ..base.clone() }
        )
        .unwrap_err(),
        mismatch(ReadbackField::CgroupProcs, "[4242]", "[77, 4242]")
    );
}

#[test]
fn start_readback_mismatches_refuse_by_field() {
    let admitted = plan(&host(), &policy(), &manifest(), &services(), &kernel()).unwrap();
    let base = good_start();
    let mismatch = |field, expected: &str, actual: &str| AdmissionError::ReadbackMismatch {
        field,
        expected: expected.into(),
        actual: actual.into(),
    };

    let cases: Vec<(StartReadback, AdmissionError)> = vec![
        (
            StartReadback {
                cgroup: CgroupReadback {
                    controllers: Some(["cpu", "memory"].map(String::from).into()),
                    ..base.cgroup.clone()
                },
                ..base.clone()
            },
            mismatch(ReadbackField::Controllers, "contains pids", "cpu memory"),
        ),
        (
            StartReadback {
                cgroup: CgroupReadback {
                    cpu_max: Some("100000 100000".into()),
                    ..base.cgroup.clone()
                },
                ..base.clone()
            },
            mismatch(ReadbackField::CpuMax, "50000 100000", "100000 100000"),
        ),
        (
            StartReadback {
                cgroup: CgroupReadback {
                    memory_swap_max: Some("max".into()),
                    ..base.cgroup.clone()
                },
                ..base.clone()
            },
            mismatch(ReadbackField::MemorySwapMax, "0", "max"),
        ),
        (
            StartReadback {
                cgroup: CgroupReadback {
                    memory_oom_group: Some("0".into()),
                    ..base.cgroup.clone()
                },
                ..base.clone()
            },
            mismatch(ReadbackField::MemoryOomGroup, "1", "0"),
        ),
        (
            StartReadback {
                cgroup: CgroupReadback { pids_max: Some("max".into()), ..base.cgroup.clone() },
                ..base.clone()
            },
            mismatch(ReadbackField::PidsMax, "64", "max"),
        ),
        (
            StartReadback {
                cgroup: CgroupReadback {
                    path: Some("0::/firecracker/os-run-agent-2".into()),
                    ..base.cgroup.clone()
                },
                ..base.clone()
            },
            mismatch(ReadbackField::CgroupPath, JAIL, "0::/firecracker/os-run-agent-2"),
        ),
        (
            StartReadback {
                vmm: VmmReadback { vcpu_count: Some(2), ..base.vmm.clone() },
                ..base.clone()
            },
            mismatch(ReadbackField::VcpuCount, "1", "2"),
        ),
        (
            StartReadback {
                vmm: VmmReadback { mem_size_mib: Some(2048), ..base.vmm.clone() },
                ..base.clone()
            },
            mismatch(ReadbackField::MemSizeMib, "1024", "2048"),
        ),
        (
            StartReadback {
                vmm: VmmReadback { smt: Some(true), ..base.vmm.clone() },
                ..base.clone()
            },
            mismatch(ReadbackField::Smt, "false", "true"),
        ),
        (
            StartReadback {
                vmm: VmmReadback { nofile: Some(1024), ..base.vmm.clone() },
                ..base.clone()
            },
            mismatch(ReadbackField::Nofile, "256", "1024"),
        ),
        (
            StartReadback {
                vmm: VmmReadback { seccomp: Some(Seccomp::Disabled), ..base.vmm.clone() },
                ..base.clone()
            },
            mismatch(ReadbackField::Seccomp, "filter", "disabled"),
        ),
    ];
    for (rb, expected) in cases {
        assert_eq!(validate(&admitted, GuestRole::Agent, &rb).unwrap_err(), expected);
    }

    // The expected jail path itself must be below the root.
    assert_eq!(
        validate_start_readback(
            &admitted,
            GuestRole::Agent,
            "0::/",
            Some(&identified_pit()),
            &base
        )
        .unwrap_err(),
        mismatch(ReadbackField::CgroupPath, "a jail cgroup below the root", "0::/")
    );
    // The agent readback against the world plan differs on memory.max first.
    assert_eq!(
        validate(&admitted, GuestRole::World, &base).unwrap_err(),
        mismatch(
            ReadbackField::MemoryMax,
            &(768u64 << 20).to_string(),
            &(1280u64 << 20).to_string()
        )
    );
}

#[test]
fn start_readback_unknowns_refuse() {
    let admitted = plan(&host(), &policy(), &manifest(), &services(), &kernel()).unwrap();
    let base = good_start();
    let cases: Vec<(StartReadback, ReadbackField)> = vec![
        (
            StartReadback {
                cgroup: CgroupReadback { controllers: None, ..base.cgroup.clone() },
                ..base.clone()
            },
            ReadbackField::Controllers,
        ),
        (
            StartReadback {
                cgroup: CgroupReadback { cpu_max: None, ..base.cgroup.clone() },
                ..base.clone()
            },
            ReadbackField::CpuMax,
        ),
        (
            StartReadback {
                cgroup: CgroupReadback { memory_max: None, ..base.cgroup.clone() },
                ..base.clone()
            },
            ReadbackField::MemoryMax,
        ),
        (
            StartReadback {
                cgroup: CgroupReadback { procs: None, ..base.cgroup.clone() },
                ..base.clone()
            },
            ReadbackField::CgroupProcs,
        ),
        (
            StartReadback {
                cgroup: CgroupReadback { path: None, ..base.cgroup.clone() },
                ..base.clone()
            },
            ReadbackField::CgroupPath,
        ),
        (StartReadback { pit: None, ..base.clone() }, ReadbackField::PitHelper),
        (
            StartReadback { vmm: VmmReadback { smt: None, ..base.vmm.clone() }, ..base.clone() },
            ReadbackField::Smt,
        ),
        (
            StartReadback { vmm: VmmReadback { nofile: None, ..base.vmm.clone() }, ..base.clone() },
            ReadbackField::Nofile,
        ),
        (
            StartReadback { vmm: VmmReadback { seccomp: None, ..base.vmm.clone() }, ..base },
            ReadbackField::Seccomp,
        ),
    ];
    for (rb, field) in cases {
        assert_eq!(
            validate(&admitted, GuestRole::Agent, &rb).unwrap_err(),
            AdmissionError::ReadbackIncomplete { field }
        );
    }
}

#[test]
fn seccomp_is_required_only_when_the_fd_topology_claims_it() {
    let conservative = openswarm_admission::WorkloadManifest {
        agent_recipe: openswarm_admission::GuestRecipe {
            fd_topology: openswarm_admission::FdTopology::PidsTimesNofile,
            ..common::agent_recipe()
        },
        ..manifest()
    };
    let admitted = plan(&host(), &policy(), &conservative, &services(), &kernel()).unwrap();
    let no_filter = StartReadback {
        vmm: VmmReadback { seccomp: Some(Seccomp::Disabled), ..good_start().vmm },
        ..good_start()
    };
    validate(&admitted, GuestRole::Agent, &no_filter).unwrap();
}

#[test]
fn readback_validation_is_the_same_in_both_profiles() {
    // Absent primitives refuse whether the plan is a development or a production one.
    let development = plan(&host(), &policy(), &manifest(), &services(), &kernel()).unwrap();
    let production_host =
        openswarm_admission::HostProfile::from_facts(common::production_host_facts()).unwrap();
    let production =
        plan(&production_host, &policy(), &manifest(), &services(), &kernel()).unwrap();
    let no_cpu_max = StartReadback {
        cgroup: CgroupReadback { cpu_max: None, ..good_start().cgroup },
        ..good_start()
    };
    for p in [&development, &production] {
        validate(p, GuestRole::Agent, &good_start()).unwrap();
        assert_eq!(
            validate(p, GuestRole::Agent, &no_cpu_max).unwrap_err(),
            AdmissionError::ReadbackIncomplete { field: ReadbackField::CpuMax }
        );
    }
}

#[test]
fn stop_readback_requires_every_owned_thing_absent() {
    validate_stop_readback(&StopReadback::CLEAN).unwrap();
    let cases = [
        (
            StopReadback { vmm_process: Presence::Present, ..StopReadback::CLEAN },
            Residue::VmmProcess,
        ),
        (
            StopReadback { uid_processes: Presence::Present, ..StopReadback::CLEAN },
            Residue::UidProcesses,
        ),
        (StopReadback { cgroup_dir: Presence::Present, ..StopReadback::CLEAN }, Residue::CgroupDir),
        (StopReadback { jail_dir: Presence::Present, ..StopReadback::CLEAN }, Residue::JailDir),
        (StopReadback { netns: Presence::Present, ..StopReadback::CLEAN }, Residue::Netns),
        (StopReadback { uid_claim: Presence::Present, ..StopReadback::CLEAN }, Residue::UidClaim),
        (StopReadback { pit_helper: Presence::Present, ..StopReadback::CLEAN }, Residue::PitHelper),
    ];
    for (rb, residue) in cases {
        assert_eq!(
            validate_stop_readback(&rb).unwrap_err(),
            AdmissionError::StopResidue { residue }
        );
    }
    let unknown = StopReadback { uid_claim: Presence::Unknown, ..StopReadback::CLEAN };
    assert_eq!(
        validate_stop_readback(&unknown).unwrap_err(),
        AdmissionError::ReadbackIncomplete { field: ReadbackField::UidClaim }
    );
    // The first failure is kept: an unknown before a present residue reports the unknown.
    let both = StopReadback {
        vmm_process: Presence::Unknown,
        pit_helper: Presence::Present,
        ..StopReadback::CLEAN
    };
    assert_eq!(
        validate_stop_readback(&both).unwrap_err(),
        AdmissionError::ReadbackIncomplete { field: ReadbackField::VmmProcess }
    );
}

/// The seam the root-frozen recipe carries and the launcher consumes: names are fixed.
#[test]
fn the_serializable_seam_has_the_documented_names() {
    let admitted = plan(&host(), &policy(), &manifest(), &services(), &kernel()).unwrap();
    let limits = serde_json::to_value(&admitted.agent_limits).unwrap();
    let keys: Vec<&str> = limits.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "cpu_max",
            "memory_max_bytes",
            "memory_swap_max_bytes",
            "memory_oom_group",
            "pids_max",
            "nofile",
            "fd_topology",
            "fd_aggregate",
            "disk",
            "host_disk_bytes",
            "vmm",
            "expected_readback",
        ]
    );
    assert_eq!(limits["cpu_max"], serde_json::json!({"quota_us": 50000, "period_us": 100000}));
    assert_eq!(
        limits["fd_topology"],
        serde_json::json!({"processes": {"count": 1, "bound": "seccomp_filter_denies_process_creation"}})
    );
    assert_eq!(
        limits["disk"]["root_drive"],
        serde_json::json!({"read_only_copy": {"image_bytes": 64 << 20}})
    );
    assert_eq!(limits["disk"]["scratch"], serde_json::json!("guest_tmpfs_bounded_by_vm"));
    assert_eq!(
        limits["vmm"],
        serde_json::json!({"vcpus": 1, "guest_memory_bytes": 1024 << 20, "smt": false})
    );
    let expected: Vec<&str> =
        limits["expected_readback"].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        expected,
        [
            "controllers",
            "cpu_max",
            "memory_max",
            "memory_swap_max",
            "memory_oom_group",
            "pids_max",
            "nofile",
            "seccomp_filter_required",
            "vcpu_count",
            "mem_size_mib",
            "smt",
        ]
    );

    // The recipe round-trips through the same names, so a frozen recipe file is the input.
    let recipe = serde_json::to_string(&common::agent_recipe()).unwrap();
    let back: openswarm_admission::GuestRecipe = serde_json::from_str(&recipe).unwrap();
    assert_eq!(back, common::agent_recipe());
    let limits_back: openswarm_admission::CgroupLimits = serde_json::from_value(limits).unwrap();
    assert_eq!(limits_back, admitted.agent_limits);
}
