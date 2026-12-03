//! The provider journey with `apple` (needs macOS ≥ 26 and `container`; ignored unless asked for
//! with `--ignored`, so a host without them reports it SKIPPED rather than passed):
//! build the guest image for arm64 (or use OPENSWARM_GUEST_IMAGE), start 4 VMs against fake edges,
//! read `ready`, all 14 probes ok, `done`, `survivors 0` from each, measure start → ready, stop
//! each and check the proof. Then, when the image carries nanocodex (built with NANOCODEX_ARM64),
//! one more sandbox runs the nanocodex client against a fake edge whose `/v1/responses` is the
//! gateway's mock model: it must play a move through `swarm` and end clean. An image built here is
//! deleted afterwards, with any base image the build pulled into the store.

mod common;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use common::*;
use openswarm_sandbox::{
    apple::{image_digests, inspect, Apple},
    EdgeAddr, Provider,
};

fn image_names() -> Vec<String> {
    let out = std::process::Command::new("container")
        .args(["image", "ls", "--format", "json"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    v.as_array()
        .map(|a| {
            a.iter().filter_map(|i| i["configuration"]["name"].as_str().map(String::from)).collect()
        })
        .unwrap_or_default()
}

/// The image under test and, when built here, the digest `build-guest.sh` printed; deleted on drop.
struct Image {
    tag: String,
    printed: Option<String>,
    built: bool,
    before: Vec<String>,
}

impl Image {
    fn get() -> Image {
        if let Ok(t) = std::env::var("OPENSWARM_GUEST_IMAGE") {
            return Image { tag: t, printed: None, built: false, before: vec![] };
        }
        let before = image_names();
        let tag = format!("openswarm-guest:sbx-{}", std::process::id());
        let ok = std::process::Command::new("just")
            .args(["guest-bins", "aarch64"])
            .current_dir(root())
            .status()
            .unwrap();
        assert!(ok.success(), "just guest-bins aarch64");
        let out = std::process::Command::new("scripts/build-guest.sh")
            .args(["aarch64", &tag])
            .current_dir(root())
            .stderr(std::process::Stdio::inherit())
            .output()
            .unwrap();
        assert!(out.status.success(), "build-guest.sh");
        let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let (t, d) = line.split_once(' ').expect("<tag> <digest>");
        assert_eq!(t, tag);
        Image { tag, printed: Some(d.to_string()), built: true, before }
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        if !self.built {
            return;
        }
        let _ =
            std::process::Command::new("container").args(["image", "delete", &self.tag]).output();
        let pulled: Vec<String> = image_names()
            .into_iter()
            .filter(|n| !self.before.contains(n) && n.starts_with("docker.io/library/debian"))
            .collect();
        if !pulled.is_empty() {
            let _ = std::process::Command::new("container")
                .args(["image", "delete"])
                .args(&pulled)
                .output();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs macOS 26+ with container 1.5.x running: run with --ignored"]
async fn four_apple_sandboxes_play_and_end_clean() {
    let img = Image::get();
    let p = Arc::new(Apple::new(4).unwrap());
    let prepared = p.prepare(&image(&img.tag)).await.unwrap();
    assert_eq!(prepared.digest_of, "manifest");
    if let Some(d) = &img.printed {
        // What build-guest.sh prints is the manifest digest the run pins.
        assert_eq!(&prepared.digest, d);
    }
    assert_eq!(image_digests(&img.tag).await.unwrap().map(|x| x.1), Some(prepared.digest.clone()));
    let tmp = short_tmp("apple");
    let run = format!("t09apple{}", std::process::id());
    let mut agents = Vec::new();
    for n in 1..=4 {
        let dir = tmp.join(format!("s{n}"));
        std::fs::create_dir_all(&dir).unwrap();
        let edge = FakeEdge::unix(&format!("local/agent-{n}"), &dir.join("edge.sock"));
        let facts = tmp.join(format!("f{n}/facts.sock"));
        agents
            .push((agent(&run, n, EdgeAddr::Unix(dir.join("edge.sock")), facts, &prepared), edge));
    }
    let t0 = Instant::now();
    let runs = journey(p, agents, Duration::from_secs(180)).await;
    let wall = t0.elapsed().as_millis() as u64;
    for r in &runs {
        assert_clean(r, 14);
        assert_eq!(
            r.edge.world.lock().unwrap().forged,
            1,
            "{}: probe 5 sends one forged header",
            r.agent
        );
        assert!(
            r.proof.checks.iter().any(|c| c == &format!("container inspect {}: not found", r.id)),
            "{:?}",
            r.proof
        );
        assert_eq!(inspect(&r.id).await.unwrap(), None);
    }
    let ready: Vec<u64> = runs.iter().filter_map(|r| r.start_to_ready_ms).collect();
    write_evidence(
        "apple",
        &prepared,
        &runs,
        serde_json::json!({"wall_ms": wall, "max_start_to_ready_ms": ready.iter().max(), "printed_digest": img.printed}),
    );

    if !has_nanocodex(&img.tag) {
        eprintln!("nanocodex smoke skipped: {} has no /usr/local/bin/nanocodex (build with NANOCODEX_ARM64)", img.tag);
    } else {
        let dir = tmp.join("s5");
        std::fs::create_dir_all(&dir).unwrap();
        let edge = FakeEdge::unix("local/agent-5", &dir.join("edge.sock"));
        let mut a = agent(
            &run,
            5,
            EdgeAddr::Unix(dir.join("edge.sock")),
            tmp.join("f5/facts.sock"),
            &prepared,
        );
        a.settings.insert("client".into(), "nanocodex".into());
        a.settings.insert("model".into(), "luna".into()); // under --local, this build takes native aliases only
        a.settings.insert("episodes".into(), "1".into());
        a.settings.insert("episode_timeout_s".into(), "120".into());
        a.memory_mib = 1024;
        let p = Arc::new(Apple::new(1).unwrap());
        let runs = journey(p, vec![(a, edge)], Duration::from_secs(240)).await;
        let r = &runs[0];
        write_evidence("apple-nanocodex", &prepared, &runs, serde_json::json!({}));
        let w = r.edge.world.lock().unwrap();
        assert!(r.facts.contains(&openswarm_proto::Fact::Ready), "{:?}", r.facts);
        assert!(w.model_calls >= 3, "view, act, final: {:?}", w.requests);
        assert_eq!(w.moves.first().map(|m| m["n"].as_u64()), Some(Some(1)), "{:?}", w.requests);
        assert_eq!(r.facts.last(), Some(&openswarm_proto::Fact::Survivors { n: 0 }));
        let done: Vec<_> =
            r.facts.iter().filter(|f| matches!(f, openswarm_proto::Fact::Done { .. })).collect();
        assert_eq!(done, [&openswarm_proto::Fact::Done { why: "runner exited 0".into() }]);
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Whether the image ships nanocodex (one throwaway container, no network).
fn has_nanocodex(tag: &str) -> bool {
    let name = format!("osb-nc-{}", std::process::id());
    let st = std::process::Command::new("container")
        .args([
            "run",
            "--rm",
            "--name",
            &name,
            "--network",
            "none",
            "--entrypoint",
            "/bin/test",
            tag,
        ])
        .args(["-x", "/usr/local/bin/nanocodex"])
        .output()
        .unwrap();
    st.status.success()
}

#[tokio::test]
#[ignore = "needs macOS 26+ with container 1.5.x running: run with --ignored"]
async fn apple_refuses_what_it_cannot_run() {
    let p = Apple::new(1).unwrap();
    let e = p.prepare(&image("openswarm-guest:no-such-tag-t09")).await.unwrap_err().to_string();
    assert_eq!(
        e,
        "image openswarm-guest:no-such-tag-t09 is not in container's store: build it with `just guest` (or pull it)"
    );
}
