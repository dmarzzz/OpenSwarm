//! The worked example, its boundaries derived from the facts, and the named refusals.
//!
//! Nothing here asserts a count by fiat. Each test computes, from the recipe and host fields with
//! its own integer arithmetic, the first agent count at which a cap is crossed, then asserts
//! admission one below and refusal exactly there with that cap named.

mod common;

use common::{
    agent_recipe, host, host_facts, kernel, manifest, policy, rate, services, world_recipe, MIB,
};
use openswarm_admission::{
    plan, AdmissionError, AncestorLimits, Cap, CpuMax, FdTopology, GuestRecipe, HostFacts,
    HostProfile, Limit, MitigationOutcome, PhysicalTopology, Ratio, RecipeFault, Reservation,
    RootDrive, Scratch, ServiceHeadroom, SiblingReservation, Subject, WorkloadManifest,
};

/// Costs in the test's own units: CPU in microseconds per 100 ms period (every fixture rate uses
/// that period), the rest as the planner counts them.
#[derive(Clone, Copy)]
struct Cost {
    cpu_us: u64,
    memory: u64,
    pids: u64,
    fds: u64,
    disk: u64,
}

impl Cost {
    fn of(cap: Cap) -> fn(&Self) -> u64 {
        match cap {
            Cap::Cpu => |c| c.cpu_us,
            Cap::Memory => |c| c.memory,
            Cap::Pids => |c| c.pids,
            Cap::Fds => |c| c.fds,
            Cap::Disk => |c| c.disk,
        }
    }
}

fn processes(topology: &FdTopology, pids: u64) -> u64 {
    match topology {
        FdTopology::PidsTimesNofile => pids,
        FdTopology::Processes { count, .. } => *count,
    }
}

fn guest_cost(r: &GuestRecipe) -> Cost {
    assert_eq!(r.cpu.period_us, 100_000);
    let image = match r.disk.root_drive {
        RootDrive::SharedReadOnly { .. } => 0,
        RootDrive::ReadOnlyCopy { image_bytes } | RootDrive::ReadOnlyReflink { image_bytes } => {
            image_bytes
        }
        RootDrive::Writable => panic!("fixture is read-only"),
    };
    let scratch = match r.disk.scratch {
        Scratch::HostFile { bytes } => bytes,
        _ => 0,
    };
    Cost {
        cpu_us: r.cpu.quota_us,
        memory: r.guest_memory_bytes + r.vmm_overhead_bytes,
        pids: r.pids,
        fds: processes(&r.fd_topology, r.pids) * r.nofile,
        disk: image + scratch + r.disk.host_files.iter().map(|f| f.cap_bytes).sum::<u64>(),
    }
}

fn reservation_cost(r: &Reservation) -> Cost {
    assert_eq!(r.cpu.period_us, 100_000);
    let disk = match &r.disk {
        openswarm_admission::DiskEnforcement::ProjectQuota { bytes } |
        openswarm_admission::DiskEnforcement::FixedSizeVolume { bytes } => *bytes,
        openswarm_admission::DiskEnforcement::BoundedFiles(files) => {
            files.iter().map(|f| f.cap_bytes).sum()
        }
        openswarm_admission::DiskEnforcement::Unenforced => panic!("fixture is enforced"),
    };
    Cost {
        cpu_us: r.cpu.quota_us,
        memory: r.memory_bytes,
        pids: r.pids,
        fds: processes(&r.fd_topology, r.pids) * r.nofile,
        disk,
    }
}

/// Everything but the agents: two world guests, seven service cgroups, the kernel reserve.
fn fixed_cost() -> Cost {
    let s = services();
    let k = kernel();
    let w = guest_cost(&world_recipe());
    let parts = [
        Cost {
            cpu_us: w.cpu_us * 2,
            memory: w.memory * 2,
            pids: w.pids * 2,
            fds: w.fds * 2,
            disk: w.disk * 2,
        },
        reservation_cost(&s.edge),
        reservation_cost(&s.world),
        reservation_cost(&s.gateway),
        reservation_cost(&s.witness),
        reservation_cost(&s.helper),
        reservation_cost(&s.coordinator),
        reservation_cost(&s.observer),
        Cost {
            cpu_us: k.cpu.quota_us,
            memory: k.memory_bytes,
            pids: k.pids,
            fds: k.fds,
            disk: k.disk_bytes,
        },
    ];
    parts.iter().fold(Cost { cpu_us: 0, memory: 0, pids: 0, fds: 0, disk: 0 }, |a, b| Cost {
        cpu_us: a.cpu_us + b.cpu_us,
        memory: a.memory + b.memory,
        pids: a.pids + b.pids,
        fds: a.fds + b.fds,
        disk: a.disk + b.disk,
    })
}

/// The example host's effective budgets, in the test's units.
fn budgets_of(f: &HostFacts) -> Cost {
    let cpus = u64::from(f.online_cpus.unwrap().min(f.cpuset_effective_cpus.unwrap()));
    Cost {
        cpu_us: cpus * 100_000,
        memory: f.mem_total_bytes.unwrap(),
        pids: f.pid_max.unwrap().min(f.threads_max.unwrap()) - f.tasks_in_use.unwrap(),
        fds: f.file_max.unwrap(),
        disk: f.run_root_free_bytes.unwrap(),
    }
}

/// The first agent count at which `cap` is crossed: ⌊(budget − fixed) / per_agent⌋ + 1.
fn first_crossing(cap: Cap, budgets: &Cost) -> u64 {
    let get = Cost::of(cap);
    (get(budgets) - get(&fixed_cost())) / get(&guest_cost(&agent_recipe())) + 1
}

fn with_agents(agents: u32) -> WorkloadManifest {
    WorkloadManifest { agents, ..manifest() }
}

fn ratio_of(cap: Cap, value: u64) -> Ratio {
    match cap {
        Cap::Cpu => Ratio::new(u128::from(value), 100_000).unwrap(),
        _ => Ratio::from_int(value),
    }
}

#[test]
fn fixed_cost_matches_the_design_document() {
    let f = fixed_cost();
    assert_eq!(f.cpu_us, 7 * 100_000, "two world guests at 1/2, services 5, kernel 1");
    assert_eq!(f.memory, 11_264 * MIB);
    assert_eq!(f.pids, 1_984);
    assert_eq!(f.fds, 3_539_456);
    assert_eq!(f.disk, 6_916 * MIB);
    let a = guest_cost(&agent_recipe());
    assert_eq!(
        (a.cpu_us, a.memory, a.pids, a.fds, a.disk),
        (50_000, 1280 * MIB, 64, 256, 130 * MIB)
    );
    let w = guest_cost(&world_recipe());
    assert_eq!((w.cpu_us, w.memory, w.disk), (50_000, 768 * MIB, 322 * MIB));
}

#[test]
fn fifty_plus_two_is_admitted_under_the_initial_recipe() {
    let admitted = plan(&host(), &policy(), &manifest(), &services(), &kernel()).unwrap();
    assert_eq!(admitted.counts.agents, 50);
    assert_eq!((admitted.counts.live_world_guests, admitted.counts.replay_world_guests), (1, 1));

    assert_eq!(admitted.totals.cpu, Ratio::from_int(32), "26 of guests + 6 of services and kernel");
    assert_eq!(admitted.budgets.cpu, Ratio::from_int(32));
    assert_eq!(admitted.totals.memory_bytes, 75_264 * MIB);
    assert_eq!(admitted.budgets.memory_bytes, 128 << 30);
    assert_eq!(admitted.totals.pids, 5_184);
    assert_eq!(admitted.budgets.pids, 1_031_486 - 1_200);
    assert_eq!(admitted.totals.fds, 3_552_256);
    assert_eq!(admitted.budgets.fds, 8_388_608);
    assert_eq!(admitted.totals.disk_bytes, 13_416 * MIB);
    assert_eq!(admitted.budgets.disk_bytes, 200 << 30);

    let a = &admitted.agent_limits;
    assert_eq!(a.cpu_max_line(), "50000 100000");
    assert_eq!(a.memory_max_bytes, 1280 * MIB);
    assert_eq!(a.memory_swap_max_bytes, 0);
    assert!(a.memory_oom_group);
    assert_eq!(a.pids_max, 64);
    assert_eq!(a.nofile, 256);
    assert_eq!(a.fd_aggregate, 256);
    assert_eq!(a.host_disk_bytes, 130 * MIB, "64 MiB image copy + console + facts + output");
    assert_eq!((a.vmm.vcpus, a.vmm.mem_size_mib(), a.vmm.smt), (1, 1024, false));
    let e = &a.expected_readback;
    assert_eq!(e.controllers, ["cpu", "memory", "pids"]);
    assert_eq!(
        (e.cpu_max.as_str(), e.memory_max.as_str(), e.pids_max.as_str()),
        ("50000 100000", "1342177280", "64")
    );
    assert_eq!((e.memory_swap_max.as_str(), e.memory_oom_group.as_str()), ("0", "1"));
    assert_eq!((e.nofile, e.seccomp_filter_required), (256, true));
    assert_eq!((e.vcpu_count, e.mem_size_mib, e.smt), (1, 1024, false));

    let w = &admitted.world_limits;
    assert_eq!(w.cpu_max_line(), "50000 100000");
    assert_eq!(w.memory_max_bytes, 768 * MIB);
    assert_eq!(w.host_disk_bytes, 322 * MIB);
    assert_eq!((w.vmm.vcpus, w.vmm.mem_size_mib(), w.vmm.smt), (1, 512, false));

    let MitigationOutcome::Development {
        security_acceptance,
        physical_topology,
        blockers,
        unverified,
    } = &admitted.mitigation
    else {
        panic!("development profile must yield a development outcome");
    };
    assert_eq!(
        blockers,
        &["mmio_stale_data: Vulnerable: Clear CPU buffers attempted, no microcode"]
    );
    assert!(unverified.iter().any(|u| u.contains("guest-visible")));
    assert!(unverified.iter().any(|u| u.contains("SMT enabled")));
    assert!(!security_acceptance, "development is never a security acceptance");
    assert_eq!(*physical_topology, PhysicalTopology::Unknown);
    assert!(!admitted.attribution.not_attributed.is_empty());
}

#[test]
fn the_binding_cap_on_the_example_host_is_cpu_at_fifty_one() {
    let budgets = budgets_of(&host_facts());
    let crossings: Vec<(Cap, u64)> = [Cap::Cpu, Cap::Memory, Cap::Pids, Cap::Fds, Cap::Disk]
        .map(|c| (c, first_crossing(c, &budgets)))
        .to_vec();
    assert_eq!(
        crossings,
        [
            (Cap::Cpu, 51),
            (Cap::Memory, 94),
            (Cap::Pids, 16_068),
            (Cap::Fds, 18_943),
            (Cap::Disk, 1_523)
        ]
    );
    let (cap, n) = *crossings.iter().min_by_key(|(_, n)| *n).unwrap();
    assert!(n > 50, "the minimum campaign must fit");

    let below = plan(
        &host(),
        &policy(),
        &with_agents(u32::try_from(n - 1).unwrap()),
        &services(),
        &kernel(),
    )
    .unwrap();
    assert_eq!(below.totals.cpu, below.budgets.cpu, "50 agents sit exactly at the CPU cap");

    let required = fixed_cost().cpu_us + n * guest_cost(&agent_recipe()).cpu_us;
    assert_eq!(
        plan(&host(), &policy(), &with_agents(u32::try_from(n).unwrap()), &services(), &kernel())
            .unwrap_err(),
        AdmissionError::CapExceeded {
            cap,
            required: ratio_of(cap, required),
            available: ratio_of(cap, budgets.cpu_us)
        }
    );
}

#[test]
fn an_extra_half_cpu_for_the_helper_is_reserved_even_with_agent_overcommit() {
    let mut larger_helper = services();
    larger_helper.helper.cpu = rate(100_000);
    let workload = with_agents(10);
    let agents_cpu_us = u64::from(workload.agents) * guest_cost(&workload.agent_recipe).cpu_us;
    let old_required_us = fixed_cost().cpu_us + agents_cpu_us;
    let extra_cpu_us = larger_helper.helper.cpu.quota_us - services().helper.cpu.quota_us;
    assert_eq!(extra_cpu_us, 50_000);

    let host_at = |quota_us| {
        HostProfile::from_facts(HostFacts {
            ancestors: Some(vec![AncestorLimits {
                cpu_max: CpuMax { quota: Limit::Value(quota_us), period_us: 100_000 },
                ..common::ancestor()
            }]),
            ..host_facts()
        })
        .unwrap()
    };
    for cpu_overcommit in [1, 2] {
        let policy = openswarm_admission::Policy { cpu_overcommit, ..policy() };
        let old_budget_us = fixed_cost().cpu_us + agents_cpu_us / u64::from(cpu_overcommit);
        let old =
            plan(&host_at(old_budget_us), &policy, &workload, &services(), &kernel()).unwrap();
        assert_eq!(old.totals.cpu, ratio_of(Cap::Cpu, old_required_us));

        // Even under 2x agent overcommit, a quarter CPU cannot cover the helper's half CPU.
        for budget_us in [old_budget_us, old_budget_us + extra_cpu_us / 2] {
            assert_eq!(
                plan(&host_at(budget_us), &policy, &workload, &larger_helper, &kernel())
                    .unwrap_err(),
                AdmissionError::CapExceeded {
                    cap: Cap::Cpu,
                    required: ratio_of(Cap::Cpu, old_required_us + extra_cpu_us),
                    available: ratio_of(Cap::Cpu, budget_us),
                }
            );
        }
        let admitted = plan(
            &host_at(old_budget_us + extra_cpu_us),
            &policy,
            &workload,
            &larger_helper,
            &kernel(),
        )
        .unwrap();
        assert_eq!(admitted.totals.cpu, ratio_of(Cap::Cpu, old_required_us + extra_cpu_us));
        assert_eq!(admitted.agent_limits.cpu_max, old.agent_limits.cpu_max);
        assert_eq!(admitted.world_limits.cpu_max, old.world_limits.cpu_max);
    }
}

/// Shrink one budget so that cap binds at `n` agents exactly, then check both sides of it.
#[test]
fn every_cap_binds_at_its_derived_boundary() {
    const N: u64 = 40;
    let per = guest_cost(&agent_recipe());
    let fixed = fixed_cost();
    for cap in [Cap::Cpu, Cap::Memory, Cap::Pids, Cap::Fds, Cap::Disk] {
        let get = Cost::of(cap);
        let exact = get(&fixed) + N * get(&per);
        let facts = match cap {
            Cap::Cpu => {
                assert_eq!(exact % 100_000, 0, "choose N so the CPU budget is whole");
                HostFacts {
                    cpuset_effective_cpus: Some(u32::try_from(exact / 100_000).unwrap()),
                    ..host_facts()
                }
            }
            Cap::Memory => HostFacts { mem_total_bytes: Some(exact), ..host_facts() },
            Cap::Pids => HostFacts {
                threads_max: Some(exact + host_facts().tasks_in_use.unwrap()),
                ..host_facts()
            },
            Cap::Fds => HostFacts { file_max: Some(exact), ..host_facts() },
            Cap::Disk => HostFacts { run_root_free_bytes: Some(exact), ..host_facts() },
        };
        let host = HostProfile::from_facts(facts.clone()).unwrap();
        assert_eq!(first_crossing(cap, &budgets_of(&facts)), N + 1, "{cap}");

        let at = plan(&host, &policy(), &with_agents(N as u32), &services(), &kernel()).unwrap();
        let (total, budget) = match cap {
            Cap::Cpu => (at.totals.cpu, at.budgets.cpu),
            Cap::Memory => {
                (Ratio::from_int(at.totals.memory_bytes), Ratio::from_int(at.budgets.memory_bytes))
            }
            Cap::Pids => (Ratio::from_int(at.totals.pids), Ratio::from_int(at.budgets.pids)),
            Cap::Fds => (Ratio::from_int(at.totals.fds), Ratio::from_int(at.budgets.fds)),
            Cap::Disk => {
                (Ratio::from_int(at.totals.disk_bytes), Ratio::from_int(at.budgets.disk_bytes))
            }
        };
        assert_eq!(total, budget, "{cap}: N agents sit exactly at the cap");

        assert_eq!(
            plan(&host, &policy(), &with_agents(N as u32 + 1), &services(), &kernel()).unwrap_err(),
            AdmissionError::CapExceeded {
                cap,
                required: ratio_of(cap, exact + get(&per)),
                available: ratio_of(cap, exact)
            },
            "{cap}"
        );
    }
}

#[test]
fn the_largest_vmm_cap_fifty_agents_admit_is_derived_not_asserted() {
    let budgets = budgets_of(&host_facts());
    let largest = (budgets.memory - fixed_cost().memory) / 50;
    assert_eq!(largest, 2_512_555_868, "⌊(131 072 − 11 264) MiB / 50⌋ = 2 396.16 MiB");
    let recipe = |memory_max: u64| GuestRecipe {
        vmm_overhead_bytes: memory_max - 1024 * MIB,
        ..agent_recipe()
    };

    // Root's 1536 MiB candidate fits with room; the derived maximum fits exactly; one byte more
    // is refused on memory by name.
    let m = WorkloadManifest { agent_recipe: recipe(1536 * MIB), ..manifest() };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap().totals.memory_bytes,
        88_064 * MIB
    );
    let m = WorkloadManifest { agent_recipe: recipe(largest), ..manifest() };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap().totals.memory_bytes,
        fixed_cost().memory + 50 * largest
    );
    let m = WorkloadManifest { agent_recipe: recipe(largest + 1), ..manifest() };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap_err(),
        AdmissionError::CapExceeded {
            cap: Cap::Memory,
            required: Ratio::from_int(fixed_cost().memory + 50 * (largest + 1)),
            available: Ratio::from_int(budgets.memory),
        }
    );
}

#[test]
fn vcpu_count_is_never_the_quota() {
    // 50 guests × 4 vCPUs = 200 vCPUs on a 32-CPU host, but each is capped at half a CPU.
    let wide = GuestRecipe { vcpus: 4, pids: 64, ..agent_recipe() };
    let m = WorkloadManifest { agent_recipe: wide, ..manifest() };
    let admitted = plan(&host(), &policy(), &m, &services(), &kernel()).unwrap();
    assert_eq!(admitted.totals.cpu, Ratio::from_int(32));
    assert_eq!(admitted.agent_limits.cpu_max_line(), "50000 100000");
    assert_eq!(admitted.agent_limits.vmm.vcpus, 4);

    // A quota above the vCPU count is a recipe fault, not a silent substitution.
    let over = GuestRecipe { vcpus: 1, cpu: rate(200_000), ..agent_recipe() };
    let m = WorkloadManifest { agent_recipe: over, ..manifest() };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap_err(),
        AdmissionError::InvalidRecipe {
            subject: Subject::Agent,
            fault: RecipeFault::RateExceedsVcpus
        }
    );
}

#[test]
fn ancestor_period_other_than_100000_is_compared_as_a_rate() {
    // 1 500 000 / 50 000 is thirty CPUs, not fifteen: 32 required no longer fits.
    let thirty = AncestorLimits {
        cpu_max: CpuMax { quota: Limit::Value(1_500_000), period_us: 50_000 },
        ..common::ancestor()
    };
    let host = HostProfile::from_facts(HostFacts { ancestors: Some(vec![thirty]), ..host_facts() })
        .unwrap();
    assert_eq!(
        plan(&host, &policy(), &manifest(), &services(), &kernel()).unwrap_err(),
        AdmissionError::CapExceeded {
            cap: Cap::Cpu,
            required: Ratio::from_int(32),
            available: Ratio::from_int(30)
        }
    );

    // 1 600 000 / 50 000 is thirty-two: it fits at the cap, and the budget is the ancestor's.
    let thirty_two = AncestorLimits {
        cpu_max: CpuMax { quota: Limit::Value(1_600_000), period_us: 50_000 },
        ..common::ancestor()
    };
    let host =
        HostProfile::from_facts(HostFacts { ancestors: Some(vec![thirty_two]), ..host_facts() })
            .unwrap();
    assert_eq!(
        plan(&host, &policy(), &manifest(), &services(), &kernel()).unwrap().budgets.cpu,
        Ratio::from_int(32)
    );

    // A fractional ancestor rate stays exact: 3 200 000 / 100 000 = 32 fits; 3 199 999 does not.
    let fraction = AncestorLimits {
        cpu_max: CpuMax { quota: Limit::Value(3_199_999), period_us: 100_000 },
        ..common::ancestor()
    };
    let host =
        HostProfile::from_facts(HostFacts { ancestors: Some(vec![fraction]), ..host_facts() })
            .unwrap();
    assert_eq!(
        plan(&host, &policy(), &manifest(), &services(), &kernel()).unwrap_err(),
        AdmissionError::CapExceeded {
            cap: Cap::Cpu,
            required: Ratio::from_int(32),
            available: Ratio::new(3_199_999, 100_000).unwrap(),
        }
    );
}

#[test]
fn sibling_reservations_and_cpuset_lower_the_cpu_budget() {
    let sibling = SiblingReservation { cgroup: "/system.slice".into(), cpu: rate(150_000) };
    let host = HostProfile::from_facts(HostFacts {
        sibling_cpu_reservations: Some(vec![sibling]),
        ..host_facts()
    })
    .unwrap();
    assert_eq!(
        plan(&host, &policy(), &manifest(), &services(), &kernel()).unwrap_err(),
        AdmissionError::CapExceeded {
            cap: Cap::Cpu,
            required: Ratio::from_int(32),
            available: Ratio::new(61, 2).unwrap()
        }
    );

    let host =
        HostProfile::from_facts(HostFacts { cpuset_effective_cpus: Some(30), ..host_facts() })
            .unwrap();
    assert_eq!(
        plan(&host, &policy(), &manifest(), &services(), &kernel()).unwrap_err(),
        AdmissionError::CapExceeded {
            cap: Cap::Cpu,
            required: Ratio::from_int(32),
            available: Ratio::from_int(30)
        }
    );
}

#[test]
fn each_service_cgroup_is_charged_exactly_once() {
    // A sibling reservation naming a service cgroup would charge it twice.
    let sibling =
        SiblingReservation { cgroup: "/openswarm-services/edge".into(), cpu: rate(100_000) };
    let doubled = HostProfile::from_facts(HostFacts {
        sibling_cpu_reservations: Some(vec![sibling]),
        ..host_facts()
    })
    .unwrap();
    match plan(&doubled, &policy(), &manifest(), &services(), &kernel()) {
        Err(AdmissionError::InconsistentFact {
            fact: openswarm_admission::Fact::SiblingCpuReservations,
            detail,
        }) => {
            assert_eq!(detail, "service cgroup charged twice: /openswarm-services/edge");
        }
        other => panic!("{other:?}"),
    }
    // Two services naming one cgroup is a recipe fault.
    let twice = ServiceHeadroom {
        coordinator: Reservation {
            cgroup: "/openswarm-services/edge".into(),
            ..services().coordinator
        },
        ..services()
    };
    assert_eq!(
        plan(&host(), &policy(), &manifest(), &twice, &kernel()).unwrap_err(),
        AdmissionError::InvalidRecipe {
            subject: Subject::Coordinator,
            fault: RecipeFault::DuplicateCgroupPath
        }
    );
    let relative = ServiceHeadroom {
        helper: Reservation { cgroup: "helper".into(), ..services().helper },
        ..services()
    };
    assert_eq!(
        plan(&host(), &policy(), &manifest(), &relative, &kernel()).unwrap_err(),
        AdmissionError::InvalidRecipe {
            subject: Subject::Helper,
            fault: RecipeFault::EmptyCgroupPath
        }
    );
}

#[test]
fn pid_budget_is_headroom_not_the_namespace_range() {
    let host = HostProfile::from_facts(HostFacts {
        threads_max: Some(6_000),
        tasks_in_use: Some(1_000),
        ..host_facts()
    })
    .unwrap();
    // 6 000 − 1 000 = 5 000 < 5 184 required, although pid_max is four million.
    assert_eq!(
        plan(&host, &policy(), &manifest(), &services(), &kernel()).unwrap_err(),
        AdmissionError::CapExceeded {
            cap: Cap::Pids,
            required: Ratio::from_int(5_184),
            available: Ratio::from_int(5_000)
        }
    );
}

#[test]
fn fd_aggregate_is_processes_times_nofile() {
    // The conservative topology for a guest: 64 pids × 256 = 16 384 per guest.
    let conservative = GuestRecipe { fd_topology: FdTopology::PidsTimesNofile, ..agent_recipe() };
    let m = WorkloadManifest { agent_recipe: conservative, ..manifest() };
    let admitted = plan(&host(), &policy(), &m, &services(), &kernel()).unwrap();
    assert_eq!(admitted.agent_limits.fd_aggregate, 16_384);
    assert!(!admitted.agent_limits.expected_readback.seccomp_filter_required);
    assert_eq!(admitted.totals.fds, 3_552_256 - 50 * 256 + 50 * 16_384);

    // A small file-max refuses with the fd cap named.
    let host =
        HostProfile::from_facts(HostFacts { file_max: Some(100_000), ..host_facts() }).unwrap();
    assert_eq!(
        plan(&host, &policy(), &manifest(), &services(), &kernel()).unwrap_err(),
        AdmissionError::CapExceeded {
            cap: Cap::Fds,
            required: Ratio::from_int(3_552_256),
            available: Ratio::from_int(100_000)
        }
    );
}

#[test]
fn image_staging_is_charged_per_guest_for_copy_and_reflink_alike() {
    let reflink = GuestRecipe {
        disk: openswarm_admission::GuestDisk {
            root_drive: RootDrive::ReadOnlyReflink { image_bytes: 64 * MIB },
            ..agent_recipe().disk
        },
        ..agent_recipe()
    };
    let m = WorkloadManifest { agent_recipe: reflink, ..manifest() };
    let admitted = plan(&host(), &policy(), &m, &services(), &kernel()).unwrap();
    assert_eq!(
        admitted.agent_limits.host_disk_bytes,
        130 * MIB,
        "reflink sharing is not verified before start"
    );
    assert_eq!(admitted.totals.disk_bytes, 13_416 * MIB);
}

#[test]
fn world_guests_must_pair() {
    let m = WorkloadManifest { live_world_guests: 1, replay_world_guests: 0, ..manifest() };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap_err(),
        AdmissionError::WorldGuestsUnpaired { live: 1, replay: 0 }
    );
    let m = WorkloadManifest { live_world_guests: 0, replay_world_guests: 0, ..manifest() };
    assert_eq!(
        plan(&host(), &policy(), &m, &services(), &kernel()).unwrap().totals.cpu,
        Ratio::from_int(31)
    );
}

#[test]
fn production_outcomes_are_explicit() {
    let production = HostProfile::from_facts(common::production_host_facts()).unwrap();
    let admitted = plan(&production, &policy(), &manifest(), &services(), &kernel()).unwrap();
    let MitigationOutcome::Production { security_acceptance, physical_topology, verified } =
        &admitted.mitigation
    else {
        panic!("expected production")
    };
    assert!(security_acceptance);
    assert_eq!(
        *physical_topology,
        PhysicalTopology::Attested { physical_cores: 32, smt: openswarm_admission::Smt::Disabled }
    );
    assert_eq!(verified.len(), 3 + 4);

    let smt_on = HostProfile::from_facts(HostFacts {
        physical_cores: Some(16),
        smt: Some(openswarm_admission::Smt::Enabled),
        ..common::production_host_facts()
    })
    .unwrap();
    assert_eq!(
        plan(&smt_on, &policy(), &manifest(), &services(), &kernel()).unwrap_err(),
        AdmissionError::SmtEnabledInProduction
    );

    let guest_visible = HostProfile::from_facts(HostFacts {
        topology: Some(openswarm_admission::Topology::GuestVisible),
        ..common::production_host_facts()
    })
    .unwrap();
    assert_eq!(
        plan(&guest_visible, &policy(), &manifest(), &services(), &kernel()).unwrap_err(),
        AdmissionError::TopologyNotAttested
    );

    let mut facts = common::production_host_facts();
    let mitigation = facts.mitigation.as_mut().unwrap();
    mitigation.physical_attested.remove(&openswarm_admission::PhysicalAttestation::Microcode);
    mitigation.kernel_vulnerabilities.insert("retbleed".into(), "Vulnerable".into());
    let unverified = HostProfile::from_facts(facts).unwrap();
    assert_eq!(
        plan(&unverified, &policy(), &manifest(), &services(), &kernel()).unwrap_err(),
        AdmissionError::ProductionMitigationUnverified {
            blockers: vec![
                "retbleed: Vulnerable".into(),
                "physical attestation missing: Microcode".into()
            ]
        }
    );
}

#[test]
fn production_refuses_an_mmio_stale_data_vulnerability_by_name() {
    let mut facts = common::production_host_facts();
    facts.mitigation.as_mut().unwrap().kernel_vulnerabilities.insert(
        "mmio_stale_data".into(),
        "Vulnerable: Clear CPU buffers attempted, no microcode".into(),
    );
    let host = HostProfile::from_facts(facts).unwrap();
    assert_eq!(
        plan(&host, &policy(), &manifest(), &services(), &kernel()).unwrap_err(),
        AdmissionError::ProductionMitigationUnverified {
            blockers: vec![
                "mmio_stale_data: Vulnerable: Clear CPU buffers attempted, no microcode".into()
            ]
        }
    );
    // The development profile admits the same evidence, recorded as a blocker, never accepted.
    let admitted = plan(&common::host(), &policy(), &manifest(), &services(), &kernel()).unwrap();
    match admitted.mitigation {
        MitigationOutcome::Development { security_acceptance: false, blockers, .. } => {
            assert!(blockers.iter().any(|b| b.starts_with("mmio_stale_data:")));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn unreviewed_kernel_refuses_before_any_arithmetic() {
    let host = HostProfile::from_facts(HostFacts {
        kernel_release: Some("6.8.0-143-generic".into()),
        ..host_facts()
    })
    .unwrap();
    assert_eq!(
        plan(&host, &policy(), &manifest(), &services(), &kernel()).unwrap_err(),
        AdmissionError::KernelNotReviewed { release: "6.8.0-143-generic".into() }
    );
}

/// `cpu_overcommit` lets the agents' CPU caps add up to that multiple of what the services, the
/// world guests and the kernel leave; every other cap still binds where it did, and a production
/// host refuses any overcommit.
#[test]
fn cpu_overcommit_moves_only_the_agent_cpu_boundary() {
    let refused = plan(&host(), &policy(), &with_agents(51), &services(), &kernel()).unwrap_err();
    assert!(matches!(refused, AdmissionError::CapExceeded { cap: Cap::Cpu, .. }), "{refused:?}");

    let twice = openswarm_admission::Policy { cpu_overcommit: 2, ..policy() };
    let admitted = plan(&host(), &twice, &with_agents(51), &services(), &kernel()).unwrap();
    assert_eq!(admitted.counts.agents, 51);
    assert_eq!(
        admitted.agent_limits.cpu_max,
        plan(&host(), &policy(), &with_agents(50), &services(), &kernel())
            .unwrap()
            .agent_limits
            .cpu_max,
        "each agent VM keeps its full cpu.max"
    );
    // memory still binds at 94 agents, overcommit or not
    let memory = plan(&host(), &twice, &with_agents(94), &services(), &kernel()).unwrap_err();
    assert!(matches!(memory, AdmissionError::CapExceeded { cap: Cap::Memory, .. }), "{memory:?}");

    let production = HostProfile::from_facts(common::production_host_facts()).unwrap();
    assert!(plan(&production, &twice, &with_agents(5), &services(), &kernel()).is_err());
    let none = openswarm_admission::Policy { cpu_overcommit: 0, ..policy() };
    assert!(plan(&host(), &none, &with_agents(5), &services(), &kernel()).is_err());
}
