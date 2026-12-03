//! The provider journeys with `firecracker` (Linux with KVM, as root; `#[ignore]`d, run with
//! `--ignored`): 8 microVMs under the jailer against fake edges, all 14 probes ok (no interface but
//! `lo`), the scripted client's moves through vsock, `done`, `survivors 0`, every jail, cgroup and
//! netns removed; kernel boot → ready and host memory per VM recorded. Then a VM whose edge answers
//! `/world/rules` with 503: its `edge-rules` probes fail, so it never says `ready` and its runner
//! never starts (the world is never waited on, so never opened).
//!
//! Needs the guest image (OPENSWARM_GUEST_IMAGE, default `openswarm-guest:dev`) with its drive
//! built by `sudo scripts/build-rootfs.sh <image> <OPENSWARM_FC_DRIVES>`, and OPENSWARM_FC_KERNEL;
//! docs/SANDBOXES.md.

mod common;

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use common::*;
use openswarm_proto::Fact;
use openswarm_sandbox::{
    firecracker::{jail_id, Config, Firecracker, LifecycleControl},
    startup::{Cleanup, Coverage, Progress, Snapshot, Stage},
    AgentSandbox, BoxFut, EdgeAddr, ImageSpec, PreparedImage, Provider, Sandbox,
};
use serde_json::json;

const CGROUPS: &str = "/sys/fs/cgroup/firecracker";

/// Retain provider progress until the existing journey has stopped every owned sandbox.
/// This exercises owned provider coverage, not registered native-helper admission.
struct ObservedProvider {
    inner: Firecracker,
    observations: Mutex<Vec<(String, Snapshot, Duration)>>,
}

impl Provider for ObservedProvider {
    fn kind(&self) -> &'static str {
        self.inner.kind()
    }

    fn prepare<'a>(&'a self, image: &'a ImageSpec) -> BoxFut<'a, anyhow::Result<PreparedImage>> {
        self.inner.prepare(image)
    }

    fn start<'a>(
        &'a self,
        agent: &'a AgentSandbox,
    ) -> BoxFut<'a, anyhow::Result<Box<dyn Sandbox>>> {
        Box::pin(async move {
            let origin = Instant::now();
            let mut progress = Progress::new(origin);
            let result = self
                .inner
                .start_owned_observed(
                    agent,
                    &jail_id(&agent.run, &agent.agent)?,
                    Arc::new(LifecycleControl::default()),
                    None,
                    Some(&mut progress),
                )
                .await;
            self.observations.lock().unwrap().push((
                agent.agent.clone(),
                progress.snapshot(),
                origin.elapsed(),
            ));
            result
        })
    }
}

fn assert_cold_progress(snapshot: &Snapshot, elapsed: Duration) {
    assert_eq!(snapshot.coverage, Some(Coverage::Cold));
    assert_eq!(snapshot.cleanup, Cleanup::NotEntered);
    let mut prior_end = Duration::ZERO;
    for stage in [
        Stage::Preflight,
        Stage::PermitWait,
        Stage::Claim,
        Stage::Namespace,
        Stage::Assets,
        Stage::ConfigRelay,
        Stage::Spawn,
        Stage::Verify,
    ] {
        let interval = snapshot.interval(stage).unwrap_or_else(|| panic!("missing {stage:?}"));
        assert!(interval.complete, "partial {stage:?}");
        assert!(interval.offset >= prior_end, "overlap at {stage:?}");
        prior_end = interval.offset + interval.elapsed;
        assert!(prior_end <= elapsed, "{stage:?} outside owned start");
    }
    // The non-admitted provider journey does not acquire the registered-host PIT lock.
    assert!(snapshot.interval(Stage::PitAcquire).is_none());
    assert!(snapshot.interval(Stage::Restore).is_none());
    assert!(snapshot.interval(Stage::Cleanup).is_none());
}

fn image_ref() -> String {
    std::env::var("OPENSWARM_GUEST_IMAGE").unwrap_or_else(|_| "openswarm-guest:dev".into())
}

/// Peak host memory per VM while it runs: the jail cgroup's `memory.current` and Firecracker's
/// `VmRSS`, in KiB.
#[derive(Default, Clone, Copy, serde::Serialize)]
struct Mem {
    cgroup_kib: u64,
    rss_kib: u64,
}

fn sample(
    ids: Vec<String>,
) -> (Arc<Mutex<BTreeMap<String, Mem>>>, tokio::sync::watch::Sender<bool>) {
    let peaks: Arc<Mutex<BTreeMap<String, Mem>>> = Arc::default();
    let (stop, mut rx) = tokio::sync::watch::channel(false);
    let p = peaks.clone();
    tokio::spawn(async move {
        while !*rx.borrow() {
            for id in &ids {
                let cg = Path::new(CGROUPS).join(id);
                let cur = std::fs::read_to_string(cg.join("memory.current"))
                    .ok()
                    .and_then(|s| s.trim().parse().ok());
                let rss = std::fs::read_to_string(cg.join("cgroup.procs"))
                    .ok()
                    .and_then(|s| s.lines().next().map(String::from))
                    .and_then(|pid| std::fs::read_to_string(format!("/proc/{pid}/status")).ok())
                    .and_then(|s| {
                        s.lines().find_map(|l| {
                            l.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse().ok()
                        })
                    });
                let mut m = p.lock().unwrap();
                let e = m.entry(id.clone()).or_default();
                e.cgroup_kib = e.cgroup_kib.max(cur.unwrap_or(0) / 1024);
                e.rss_kib = e.rss_kib.max(rss.unwrap_or(0));
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                _ = rx.changed() => {}
            }
        }
    });
    (peaks, stop)
}

fn timing(facts: &[Fact], phase: &str) -> Option<u64> {
    facts.iter().find_map(|f| match f {
        Fact::Timing { phase: p, ms } if p == phase => Some(*ms),
        _ => None,
    })
}

fn assert_torn_down(r: &AgentRun) {
    let id = &r.id;
    for want in
        [format!("cgroup {CGROUPS}/{id}: removed"), format!("netns /run/netns/{id}: removed")]
    {
        assert!(r.proof.checks.contains(&want), "{}: {want} not in {:?}", r.agent, r.proof.checks);
    }
    assert!(
        r.proof.checks.iter().any(|c| c.starts_with("jail ") && c.ends_with(": removed")),
        "{:?}",
        r.proof
    );
    assert!(
        r.proof.checks.iter().any(|c| c.starts_with("kill(") && c.ends_with("no such process")),
        "{:?}",
        r.proof
    );
    assert!(!Path::new(CGROUPS).join(id).exists());
    assert!(!Path::new("/run/netns").join(id).exists());
    let jail = Config::from_env().chroot_base.join("firecracker").join(id);
    assert!(!jail.exists(), "{}", jail.display());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Linux, KVM, root, firecracker + jailer v1.17, the kernel and the guest drive"]
async fn eight_firecracker_vms_play_and_end_clean() {
    let p = Arc::new(ObservedProvider {
        inner: Firecracker::new(Config::from_env(), 8).unwrap(),
        observations: Mutex::new(Vec::with_capacity(8)),
    });
    let prepared = p.prepare(&image(&image_ref())).await.unwrap();
    assert_eq!(prepared.digest_of, "image-id");
    let tmp = short_tmp("fc");
    let run = format!("t11fc{}", std::process::id());
    let mut agents = Vec::new();
    let mut ids = Vec::new();
    for n in 1..=8 {
        let dir = tmp.join(format!("s{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        let edge = FakeEdge::unix(&format!("local/agent-{n}"), &dir.join("edge.sock"));
        let facts = tmp.join(format!("f{n}/facts.sock"));
        ids.push(jail_id(&run, &format!("local/agent-{n}")).unwrap());
        agents
            .push((agent(&run, n, EdgeAddr::Unix(dir.join("edge.sock")), facts, &prepared), edge));
    }
    let (peaks, stop_sampling) = sample(ids);
    let t0 = Instant::now();
    let runs = journey(p.clone(), agents, Duration::from_secs(120)).await;
    let wall = t0.elapsed().as_millis() as u64;
    let _ = stop_sampling.send(true);
    let peaks = peaks.lock().unwrap().clone();
    // All journey workers have joined and stopped their sandboxes before diagnostic assertions.
    let observations = p.observations.lock().unwrap();
    assert_eq!(observations.len(), 8);
    for r in &runs {
        let observed: Vec<_> =
            observations.iter().filter(|(agent, _, _)| agent == &r.agent).collect();
        assert_eq!(observed.len(), 1);
        assert_cold_progress(&observed[0].1, observed[0].2);
    }
    drop(observations);
    let mut per_vm = Vec::new();
    for r in &runs {
        assert_clean(r, 14);
        assert_eq!(
            r.edge.world.lock().unwrap().forged,
            1,
            "{}: probe 5 sends one forged header",
            r.agent
        );
        let iface: Vec<_> = r
            .facts
            .iter()
            .filter_map(|f| match f {
                Fact::Probe { name, detail, .. } if name.ends_with("/no-iface") => {
                    Some(detail.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(iface, ["interfaces [lo]; default routes []"; 2], "{}", r.agent);
        assert_torn_down(r);
        let (boot, ready) = (timing(&r.facts, "boot").unwrap(), timing(&r.facts, "ready").unwrap());
        let mem = peaks.get(&r.id).copied().unwrap_or_default();
        per_vm.push(json!({
            "agent": r.agent, "kernel_boot_to_init_ms": boot, "init_to_ready_ms": ready,
            "guest_boot_to_ready_ms": boot + ready, "host_start_to_ready_ms": r.start_to_ready_ms,
            "peak_cgroup_memory_mib": mem.cgroup_kib / 1024, "peak_firecracker_rss_mib": mem.rss_kib / 1024,
        }));
    }
    let console: Vec<_> =
        (1..=8).map(|n| std::fs::read_to_string(tmp.join(format!("f{n}/console.log")))).collect();
    let console_bytes: Vec<usize> =
        console.iter().map(|c| c.as_ref().map_or(0, String::len)).collect();
    write_evidence(
        "firecracker",
        &prepared,
        &runs,
        json!({"wall_ms": wall, "per_vm": per_vm, "console_log_bytes": console_bytes,
               "console_agent_1": console[0].as_deref().unwrap_or("")}),
    );
    for v in &per_vm {
        println!("{v}");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Linux, KVM, root, firecracker + jailer v1.17, the kernel and the guest drive"]
async fn a_failed_probe_stops_the_guest_before_ready() {
    let p = Arc::new(Firecracker::new(Config::from_env(), 1).unwrap());
    let prepared = p.prepare(&image(&image_ref())).await.unwrap();
    let tmp = short_tmp("fcfail");
    let run = format!("t11ff{}", std::process::id());
    let dir = tmp.join("s1");
    std::fs::create_dir_all(&dir).unwrap();
    let edge = FakeEdge::unix("local/agent-1", &dir.join("edge.sock"));
    edge.world.lock().unwrap().fail_rules = true;
    let a =
        agent(&run, 1, EdgeAddr::Unix(dir.join("edge.sock")), tmp.join("f1/facts.sock"), &prepared);
    let runs = journey(p, vec![(a, edge)], Duration::from_secs(60)).await;
    let r = &runs[0];
    write_evidence("firecracker-probe-fail", &prepared, &runs, json!({}));
    assert!(!r.facts.contains(&Fact::Ready), "{:?}", r.facts);
    let failed: Vec<&str> = r
        .facts
        .iter()
        .filter_map(|f| match f {
            Fact::Probe { name, ok: false, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(failed, ["root/edge-rules", "agent/edge-rules"], "{:?}", r.facts);
    let done: Vec<&str> = r
        .facts
        .iter()
        .filter_map(|f| if let Fact::Done { why } = f { Some(why.as_str()) } else { None })
        .collect();
    assert_eq!(done.len(), 1, "{:?}", r.facts);
    assert!(
        done[0].starts_with("probe failed: ") &&
            done[0].contains("/edge-rules: GET /world/rules: 503"),
        "{done:?}"
    );
    assert_eq!(r.facts.last(), Some(&Fact::Survivors { n: 0 }));
    let w = r.edge.world.lock().unwrap();
    assert!(
        w.requests.iter().all(|q| !q.starts_with("GET /world/wait") && !q.starts_with("POST")),
        "{:?}",
        w.requests
    );
    assert_eq!(w.state, "waiting", "the world was never opened");
    drop(w);
    assert_torn_down(r);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Warm path end to end on the worker: the helper builds the root-listed template (template boot,
/// sealed, pause, /snapshot/create, STOP, publish), then a warm START restores a clone that must
/// report facts, restored, bound, launches, probes and ready, and STOP must read back complete.
#[test]
#[ignore = "NATIVE ONLY: needs Linux x86-64, KVM, root, Firecracker + jailer 1.17, a guest kernel \
            with CONFIG_VMGENID=y and the C11 guest image; run through the lifecycle helper"]
fn warm_restore_through_the_helper() {
    panic!("native warm acceptance runs on the dedicated worker, never as a portable pass");
}
