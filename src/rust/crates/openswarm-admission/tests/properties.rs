//! Property tests with a seeded generator (the workspace has no proptest): an admitted plan
//! never exceeds any effective cap, its per-recipe limits are the recipe, and a refusal is the
//! same refusal every time.

mod common;

use common::{kernel, policy, services, MIB};
use openswarm_admission::{
    plan, AdmissionError, AncestorLimits, Cap, CpuMax, CpuRate, FdTopology, GuestRecipe, HostFacts,
    HostProfile, KernelHeadroom, Limit, ProcessBound, Ratio, ServiceHeadroom, SiblingReservation,
    WorkloadManifest,
};

/// xorshift64*, seeded; retained seeds reproduce a failure.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.below(hi - lo + 1)
    }

    fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
}

fn random_recipe(rng: &mut Rng) -> GuestRecipe {
    let vcpus = rng.range(1, 8) as u32;
    let period_us = [100_000, 50_000, 20_000, 250_000][rng.below(4) as usize];
    let quota_us = rng.range(1_000, u64::from(vcpus) * period_us);
    let pids = rng.range(u64::from(vcpus) + 2, 256);
    let fd_topology = if rng.chance(2) {
        FdTopology::PidsTimesNofile
    } else {
        let bound = if rng.chance(2) {
            ProcessBound::SeccompFilterDeniesProcessCreation
        } else {
            ProcessBound::TasksMax
        };
        FdTopology::Processes { count: rng.range(1, pids), bound }
    };
    GuestRecipe {
        vcpus,
        cpu: CpuRate { quota_us, period_us },
        guest_memory_bytes: rng.range(128, 2048) * MIB,
        vmm_overhead_bytes: rng.range(1, 512) * MIB,
        pids,
        nofile: rng.range(1, 65_536),
        fd_topology,
        disk: common::agent_recipe().disk,
    }
}

fn random_host(rng: &mut Rng) -> HostFacts {
    let physical = rng.range(4, 64) as u32;
    let smt = rng.chance(2);
    let online = if smt { physical * 2 } else { physical };
    let period = [100_000, 50_000, 10_000][rng.below(3) as usize];
    // Draw the ancestor's cap in CPUs, then express it in the ancestor's own period.
    let quota = if rng.chance(2) {
        Limit::Max
    } else {
        Limit::Value(rng.range(u64::from(online / 2), u64::from(online)) * period)
    };
    let ancestor = AncestorLimits {
        path: "/firecracker".into(),
        cpu_max: CpuMax { quota, period_us: period },
        memory_max: if rng.chance(2) { Limit::Max } else { Limit::Value(rng.range(16, 512) << 30) },
        pids_max: if rng.chance(2) { Limit::Max } else { Limit::Value(rng.range(10_000, 100_000)) },
    };
    let threads_max = rng.range(20_000, 2_000_000);
    let sibling = SiblingReservation {
        cgroup: "/system.slice".into(),
        cpu: CpuRate { quota_us: 50_000, period_us: 100_000 },
    };
    HostFacts {
        physical_cores: Some(physical),
        smt: Some(if smt {
            openswarm_admission::Smt::Enabled
        } else {
            openswarm_admission::Smt::Disabled
        }),
        online_cpus: Some(online),
        cpuset_effective_cpus: Some(rng.range(u64::from(online / 2), u64::from(online)) as u32),
        ancestors: Some(vec![ancestor]),
        sibling_cpu_reservations: Some(if rng.chance(3) { vec![sibling] } else { vec![] }),
        mem_total_bytes: Some(rng.range(16, 512) << 30),
        run_root_free_bytes: Some(rng.range(1, 1024) << 30),
        file_max: Some(rng.range(1_000_000, 100_000_000)),
        threads_max: Some(threads_max),
        tasks_in_use: Some(rng.range(0, threads_max / 2)),
        ..common::host_facts()
    }
}

fn random_manifest(rng: &mut Rng) -> WorkloadManifest {
    let worlds = if rng.chance(3) { 0 } else { 1 };
    WorkloadManifest {
        agents: rng.range(1, 64) as u32,
        agent_recipe: random_recipe(rng),
        live_world_guests: worlds,
        replay_world_guests: worlds,
        world_recipe: random_recipe(rng),
        agent_templated: false,
    }
}

fn exact_cpu(rate: &CpuRate) -> Ratio {
    rate.ratio().unwrap()
}

fn processes(topology: &FdTopology, pids: u64) -> u64 {
    match topology {
        FdTopology::PidsTimesNofile => pids,
        FdTopology::Processes { count, .. } => *count,
    }
}

#[test]
fn admitted_plans_never_exceed_any_effective_cap() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let (mut admitted, mut refused) = (0, 0);
    for _ in 0..4_000 {
        let facts = random_host(&mut rng);
        let Ok(host) = HostProfile::from_facts(facts.clone()) else { continue };
        let manifest = random_manifest(&mut rng);
        let services = services();
        let kernel = kernel();
        match plan(&host, &policy(), &manifest, &services, &kernel) {
            Ok(p) => {
                admitted += 1;
                // Independent recomputation of the budgets from the facts.
                let mut cpu =
                    Ratio::from_int(u64::from(host.online_cpus.min(host.cpuset_effective_cpus)));
                if let Some(r) = host.ancestors[0].cpu_max.rate().unwrap() {
                    cpu = cpu.min(r).unwrap();
                }
                for s in &host.sibling_cpu_reservations {
                    cpu = cpu.checked_sub(exact_cpu(&s.cpu)).unwrap().unwrap();
                }
                assert_eq!(p.budgets.cpu, cpu);
                assert_eq!(
                    p.budgets.memory_bytes,
                    host.ancestors[0].memory_max.min_with(host.mem_total_bytes)
                );
                assert_eq!(
                    p.budgets.pids,
                    host.ancestors[0].pids_max.min_with(host.pid_max.min(host.threads_max)) -
                        host.tasks_in_use
                );
                assert_eq!(p.budgets.fds, host.file_max);
                assert_eq!(p.budgets.disk_bytes, host.run_root_free_bytes);

                assert!(p.totals.cpu.le(&p.budgets.cpu).unwrap());
                assert!(p.totals.memory_bytes <= p.budgets.memory_bytes);
                assert!(p.totals.pids <= p.budgets.pids);
                assert!(p.totals.fds <= p.budgets.fds);
                assert!(p.totals.disk_bytes <= p.budgets.disk_bytes);

                // Independent recomputation of the totals from the manifest.
                let a = &manifest.agent_recipe;
                let w = &manifest.world_recipe;
                let n = u64::from(manifest.agents);
                let worlds = u64::from(manifest.live_world_guests + manifest.replay_world_guests);
                let mut cpu = exact_cpu(&a.cpu).checked_mul_int(n).unwrap();
                cpu = cpu.checked_add(exact_cpu(&w.cpu).checked_mul_int(worlds).unwrap()).unwrap();
                for (_, r) in services.each() {
                    cpu = cpu.checked_add(exact_cpu(&r.cpu)).unwrap();
                }
                cpu = cpu.checked_add(exact_cpu(&kernel.cpu)).unwrap();
                assert_eq!(p.totals.cpu, cpu);
                let fixed_memory: u64 =
                    services.each().iter().map(|(_, r)| r.memory_bytes).sum::<u64>() +
                        kernel.memory_bytes;
                assert_eq!(
                    p.totals.memory_bytes,
                    n * (a.guest_memory_bytes + a.vmm_overhead_bytes) +
                        worlds * (w.guest_memory_bytes + w.vmm_overhead_bytes) +
                        fixed_memory
                );

                // The per-recipe limits are the recipe, verbatim, and the expected readback is
                // their rendering.
                let l = &p.agent_limits;
                assert_eq!(l.cpu_max, a.cpu);
                assert_eq!(l.memory_max_bytes, a.guest_memory_bytes + a.vmm_overhead_bytes);
                assert_eq!(l.pids_max, a.pids);
                assert_eq!(l.nofile, a.nofile);
                assert_eq!(l.vmm.vcpus, a.vcpus);
                assert_eq!(l.vmm.guest_memory_bytes, a.guest_memory_bytes);
                assert!(!l.vmm.smt);
                assert_eq!(l.memory_swap_max_bytes, 0);
                assert!(l.memory_oom_group);
                assert_eq!(l.fd_aggregate, processes(&a.fd_topology, a.pids) * a.nofile);
                assert_eq!(l.expected_readback.cpu_max, a.cpu.cpu_max_line());
                assert_eq!(l.expected_readback.memory_max, l.memory_max_bytes.to_string());
                assert_eq!(l.expected_readback.pids_max, a.pids.to_string());
                assert_eq!(l.expected_readback.nofile, a.nofile);
                assert_eq!(l.expected_readback.mem_size_mib * MIB, a.guest_memory_bytes);
                assert_eq!(
                    l.expected_readback.seccomp_filter_required,
                    matches!(
                        a.fd_topology,
                        FdTopology::Processes {
                            bound: ProcessBound::SeccompFilterDeniesProcessCreation,
                            ..
                        }
                    )
                );
                assert_eq!(p.world_limits.cpu_max, w.cpu);
                assert_eq!(
                    p.world_limits.memory_max_bytes,
                    w.guest_memory_bytes + w.vmm_overhead_bytes
                );
            }
            Err(e) => {
                refused += 1;
                match &e {
                    AdmissionError::CapExceeded { required, available, .. } => {
                        assert!(!required.le(available).unwrap(), "{e}");
                    }
                    AdmissionError::InvalidRecipe { .. } |
                    AdmissionError::InconsistentFact { .. } => {}
                    other => panic!("unexpected refusal from well-formed random inputs: {other}"),
                }
            }
        }
    }
    assert!(admitted > 200, "{admitted} admitted, {refused} refused");
    assert!(refused > 200, "{admitted} admitted, {refused} refused");
}

#[test]
fn refusals_are_stable_across_repetition_and_rendering() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let mut seen = 0;
    for _ in 0..2_000 {
        let facts = random_host(&mut rng);
        let Ok(host) = HostProfile::from_facts(facts) else { continue };
        let manifest = random_manifest(&mut rng);
        let first = plan(&host, &policy(), &manifest, &services(), &kernel());
        for _ in 0..3 {
            let again = plan(&host, &policy(), &manifest, &services(), &kernel());
            assert_eq!(first, again);
            if let (Err(a), Err(b)) = (&first, &again) {
                assert_eq!(a.to_string(), b.to_string());
                seen += 1;
            }
        }
    }
    assert!(seen > 0);

    // The rendered names are fixed strings a receipt can rely on.
    let err = AdmissionError::CapExceeded {
        cap: Cap::Cpu,
        required: Ratio::new(65, 2).unwrap(),
        available: Ratio::from_int(32),
    };
    assert_eq!(err.to_string(), "cpu cap exceeded: required 65/2, available 32");
    assert_eq!(Cap::Fds.name(), "fds");
    assert_eq!(openswarm_admission::Fact::ThreadsMax.name(), "threads_max");
}

#[test]
fn random_recipes_against_a_fixed_host_bind_on_the_predicted_cap() {
    // For each random recipe, the first crossing count per cap is computed independently; the
    // planner must admit one below the smallest and refuse exactly at it with that cap.
    let mut rng = Rng(0x0123_4567_89AB_CDEF);
    let host = common::host();
    let services = services();
    let kernel = kernel();
    let mut checked = 0;
    for _ in 0..500 {
        let recipe = GuestRecipe {
            cpu: CpuRate { quota_us: rng.range(1_000, 100_000), period_us: 100_000 },
            vcpus: 1,
            ..random_recipe(&mut rng)
        };
        let base =
            WorkloadManifest { agents: 1, agent_recipe: recipe.clone(), ..common::manifest() };
        let Ok(one) = plan(&host, &policy(), &base, &services, &kernel) else { continue };
        let per_cpu_us = recipe.cpu.quota_us;
        let fixed_cpu_us = 100_000 * 7; // two world guests at ½, services 5, kernel 1
        let per_mem = recipe.guest_memory_bytes + recipe.vmm_overhead_bytes;
        let fixed_mem = one.totals.memory_bytes - per_mem;
        let per_fds = processes(&recipe.fd_topology, recipe.pids) * recipe.nofile;
        let fixed_fds = one.totals.fds - per_fds;
        let fixed_pids = one.totals.pids - recipe.pids;
        let per_disk = one.agent_limits.host_disk_bytes;
        let fixed_disk = one.totals.disk_bytes - per_disk;
        let crossings = [
            (Cap::Cpu, (32 * 100_000 - fixed_cpu_us) / per_cpu_us + 1),
            (Cap::Memory, ((128u64 << 30) - fixed_mem) / per_mem + 1),
            (Cap::Pids, (one.budgets.pids - fixed_pids) / recipe.pids + 1),
            (Cap::Fds, (one.budgets.fds - fixed_fds) / per_fds + 1),
            (Cap::Disk, (one.budgets.disk_bytes - fixed_disk) / per_disk + 1),
        ];
        let (cap, n) = *crossings.iter().min_by_key(|(_, n)| *n).unwrap();
        let Ok(n_u32) = u32::try_from(n) else { continue };
        let below = plan(
            &host,
            &policy(),
            &WorkloadManifest { agents: n_u32 - 1, ..base.clone() },
            &services,
            &kernel,
        );
        assert!(below.is_ok(), "{cap} at {n}: {below:?}");
        match plan(
            &host,
            &policy(),
            &WorkloadManifest { agents: n_u32, ..base },
            &services,
            &kernel,
        ) {
            Err(AdmissionError::CapExceeded { cap: got, .. }) => assert_eq!(got, cap, "at {n}"),
            other => panic!("{cap} at {n}: {other:?}"),
        }
        checked += 1;
    }
    assert!(checked > 100, "{checked}");
}

#[test]
fn service_and_kernel_headroom_are_charged_against_the_same_caps() {
    let host = common::host();
    let manifest = common::manifest();
    let big_kernel = KernelHeadroom { memory_bytes: 128 << 30, ..kernel() };
    assert!(matches!(
        plan(&host, &policy(), &manifest, &services(), &big_kernel).unwrap_err(),
        AdmissionError::CapExceeded { cap: Cap::Memory, .. }
    ));
    let big_edge = ServiceHeadroom {
        edge: openswarm_admission::Reservation { pids: 2_000_000, ..services().edge },
        ..services()
    };
    assert!(matches!(
        plan(&host, &policy(), &manifest, &big_edge, &kernel()).unwrap_err(),
        AdmissionError::CapExceeded { cap: Cap::Pids, .. }
    ));
}
