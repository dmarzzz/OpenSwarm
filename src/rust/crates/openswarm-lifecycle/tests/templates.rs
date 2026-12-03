//! C11 templates, pool, retirement and sweep. Portable tests live in the module; the 50-warm
//! harness below needs the native worker.

use openswarm_lifecycle::templates::{restore_waves, PoolPolicy, WarmPool};

/// 50-warm harness skeleton (RUST_SNAPSHOTS.md §3, §5): one template, `max_warm` 2, eight restores
/// in flight (seven waves), every clone bound through `RestoreBind`, then all stopped with
/// `HostReadback::complete`. Records restore p50/p95 (load → `ready`) rather than asserting a
/// budget. Steps marked NATIVE are the lifecycle helper's real START/STOP on the worker.
#[test]
#[ignore = "NATIVE ONLY: 50 Firecracker restores need root + /dev/kvm + the pinned 1.17 VMM on the \
            Linux x86-64 worker; a portable run would prove nothing about isolation or speed"]
fn fifty_warm_agents() {
    const AGENTS: u32 = 50;
    let policy = PoolPolicy::default();
    assert_eq!(restore_waves(AGENTS, policy.max_restores_in_flight), 7);
    let mut pool = WarmPool::new(policy);
    pool.register("<template id from the build record>");
    // NATIVE: build the template (START role template → sealed → pause → /snapshot/create →
    // STOP → publish), then for each wave begin_restore × 8, stage + load + facts, parked(),
    // take() + serve_bind(), wait for restored/bound/launches/ready, record load→ready ms;
    // finally STOP every handle and assert the template's three files unchanged by digest,
    // mode, nlink and inode.
    panic!("native harness: wire to the lifecycle helper on the worker; not a portable pass");
}
