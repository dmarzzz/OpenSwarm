//! The provider journey with admitted rootless Linux Docker or macOS Docker Desktop (ignored
//! unless asked for with `--ignored`, so missing Docker is SKIPPED rather than passed): 4
//! containers against fake edges whose individual sockets are bind-mounted read-only, every
//! probe ok, `done`, `survivors 0`, stop proven. Needs the guest image (OPENSWARM_GUEST_IMAGE,
//! default `openswarm-guest:dev` from `just guest`) and an admitted host profile
//! (docs/DOCKER_PROTOTYPE.md).

mod common;

use std::{sync::Arc, time::Duration};

use common::*;
use openswarm_sandbox::{docker::Docker, EdgeAddr, Provider};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs an admitted Docker host and guest image: run with --ignored"]
async fn four_docker_sandboxes_play_and_end_clean() {
    let tag =
        std::env::var("OPENSWARM_GUEST_IMAGE").unwrap_or_else(|_| "openswarm-guest:dev".into());
    let tmp = short_tmp("docker");
    let p = Arc::new(
        Docker::new(Some("CI: shared-kernel prototype"), 4)
            .unwrap()
            .with_state_dir(tmp.join("ownership")),
    );
    let prepared = p.prepare(&image(&tag)).await.unwrap();
    let run = format!("t09docker{}", std::process::id());
    let mut agents = Vec::new();
    for n in 1..=4 {
        let dir = tmp.join(format!("s{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        let edge = FakeEdge::unix(&format!("local/agent-{n}"), &dir.join("edge.sock"));
        let facts = tmp.join(format!("f{n}/facts.sock"));
        agents
            .push((agent(&run, n, EdgeAddr::Unix(dir.join("edge.sock")), facts, &prepared), edge));
    }
    let runs = journey(p, agents, Duration::from_secs(120)).await;
    for r in &runs {
        assert_clean(r, 26);
        assert!(
            r.proof.checks.iter().any(|c| c.starts_with(&format!("docker inspect {}: ", r.id))),
            "{:?}",
            r.proof
        );
    }
    write_evidence("docker", &prepared, &runs, serde_json::json!({}));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn docker_needs_a_reason() {
    let e = Docker::new(Some(" "), 1).err().unwrap().to_string();
    assert_eq!(e, "sandbox.kind = \"docker\" is weaker than a microVM and needs sandbox.reason (no silent fallback)");
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        let e = Docker::new(Some("x"), 1).err().unwrap().to_string();
        assert_eq!(e, "the docker prototype provider supports Linux and macOS only");
    }
}
