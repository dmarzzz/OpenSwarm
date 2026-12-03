//! The provider journey with `process` (always runs): 4 agents, each `swarm run` a child of the
//! host against its own loopback fake edge; the shim's facts (`ready`, probes skipped, `done`,
//! `survivors 0`); stop proven.

mod common;

use std::{sync::Arc, time::Duration};

use common::*;
use openswarm_proto::Fact;
use openswarm_sandbox::{
    process::{Process, PROBES, SKIPPED},
    EdgeAddr, Provider,
};

/// The host build of `swarm` (built here; cargo is a no-op when it is current).
fn swarm_bin() -> std::path::PathBuf {
    let out = std::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "swarm", "--message-format", "json"])
        .current_dir(root())
        .output()
        .expect("cargo build -p swarm");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["reason"] == "compiler-artifact" && v["target"]["name"] == "swarm")
        .find_map(|v| v["executable"].as_str().map(Into::into))
        .expect("an executable named swarm")
}

#[tokio::test(flavor = "multi_thread")]
async fn four_process_sandboxes_play_and_end_clean() {
    let tmp = short_tmp("proc");
    let p = Arc::new(
        Process::new(Some("rehearsal: CI without a VM"), swarm_bin(), tmp.join("work")).unwrap(),
    );
    let img = p.prepare(&image("unused")).await.unwrap();
    assert_eq!(img.digest_of, "binary");
    let mut agents = Vec::new();
    for n in 1..=4 {
        let (edge, addr) = FakeEdge::tcp(&format!("local/agent-{n}")).await;
        let facts = tmp.join(format!("a{n}/facts.sock"));
        agents.push((agent("t09proc", n, EdgeAddr::Tcp(addr), facts, &img), edge));
    }
    let runs = journey(p, agents, Duration::from_secs(60)).await;
    for r in &runs {
        assert_clean(r, PROBES.len());
        assert!(r
            .facts
            .iter()
            .all(|f| !matches!(f, Fact::Probe { detail, .. } if detail != SKIPPED)));
        assert_eq!(
            r.proof.checks.first().map(String::as_str),
            Some("runner reaped: runner exited 0")
        );
    }
    write_evidence("process", &img, &runs, serde_json::json!({}));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn a_process_sandbox_is_stopped_with_proof() {
    // A runner whose edge never answers keeps trying; stop must end it and prove the group is gone.
    let tmp = short_tmp("procstop");
    let p = Process::new(Some("rehearsal"), swarm_bin(), tmp.join("work")).unwrap();
    let img = p.prepare(&image("unused")).await.unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); // accepts, never answers
    let a =
        agent("t09stop", 1, EdgeAddr::Tcp(l.local_addr().unwrap()), tmp.join("a/facts.sock"), &img);
    let mut sb = p.start(&a).await.unwrap();
    let mut facts = sb.facts().await.unwrap();
    assert_eq!(facts.next().await.unwrap(), Some(Fact::Timing { phase: "boot".into(), ms: 0 }));
    let proof = sb.stop(Duration::from_secs(1)).await.unwrap();
    assert_eq!(proof.checks.len(), 2, "{proof:?}");
    assert_eq!(proof.checks[0], "runner reaped: runner killed by signal 15");
    assert!(proof.checks[1].ends_with(": empty (kill 0 says ESRCH)"), "{proof:?}");
    let mut rest = Vec::new();
    while let Some(f) = facts.next().await.unwrap() {
        rest.push(f);
    }
    assert_eq!(rest.last(), Some(&Fact::Survivors { n: 0 }));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn process_needs_a_reason_and_a_tcp_edge() {
    let e = Process::new(None, "/bin/false".into(), "/tmp".into()).err().unwrap().to_string();
    assert_eq!(e, "sandbox.kind = \"process\" is weaker than a microVM and needs sandbox.reason (no silent fallback)");
}
