//! The newcomer's path as commands (`src/docs/WORLD_UX.md`, slices 1 and 2): `new --from-lab`,
//! `params`, `check` (a typo names the nearest knob, an out-of-range value is refused), `play`
//! (determinism and replay verdicts, the project's edited knobs), a world that depends on Python's
//! set order failing `play`, and the lab ids the catalog cannot rerun. The world programs run
//! through `uv` from this checkout (a world file outside the catalog only with `--host-dev`).

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

/// A scratch directory of this test's own, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "osw-project-cli-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn openswarm(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_openswarm"))
        .args(args)
        .current_dir(dir)
        .env("OPENSWARM_DEV_ROOT", repo_root())
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn a_lab_experiment_becomes_a_project_whose_knobs_are_checked_and_played() {
    let s = Scratch::new("lab");
    let o =
        openswarm(&s.0, &["new", "road-trust", "--from-lab", "mapnet-v4-m1-r1", "--arm", "peers"]);
    assert!(o.status.success(), "{}", text(&o));
    let p = s.0.join("road-trust");
    assert!(p.join("openswarm.toml").is_file() && p.join("openswarm.lock").is_file());

    let o = openswarm(&p, &["params"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    let row = t.lines().find(|l| l.starts_with("inventedPenalty")).unwrap_or_default();
    assert!(row.contains("int") && row.contains("0..100"), "{t}");
    assert!(t.contains("lab") && t.contains("current"), "{t}");

    // the newcomer's edit: one knob, fewer agents for a quick play
    let spec = std::fs::read_to_string(p.join("openswarm.toml")).unwrap();
    let edited = spec.replace("params = {", "params = {inventedPenalty = 4, ");
    std::fs::write(p.join("openswarm.toml"), &edited).unwrap();
    let o = openswarm(&p, &["check"]);
    assert!(o.status.success(), "{}", text(&o));

    std::fs::write(p.join("typo.toml"), edited.replace("inventedPenalty =", "inventedPenalt ="))
        .unwrap();
    let o = openswarm(&p, &["check", "typo.toml"]);
    let t = text(&o);
    assert_eq!(o.status.code(), Some(1), "{t}");
    assert!(t.contains("did you mean \"inventedPenalty\"?") && t.contains("\nfix: "), "{t}");

    std::fs::write(
        p.join("range.toml"),
        edited.replace("inventedPenalty = 4", "inventedPenalty = 100000"),
    )
    .unwrap();
    let o = openswarm(&p, &["check", "range.toml"]);
    let t = text(&o);
    assert_eq!(o.status.code(), Some(1), "{t}");
    assert!(t.contains("expected 0 <= value <= 100"), "{t}");

    std::fs::write(p.join("teams.toml"), edited.replace("count = 50", "count = 8")).unwrap();
    let o = openswarm(&p, &["check", "teams.toml"]);
    assert!(text(&o).contains("covering all 8 agents"), "{}", text(&o));

    let o = openswarm(&p, &["play", "--agents", "5", "--seconds", "30"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    for want in
        ["determinism: PASS", "replay: PASS", "inventedPenalty=4", "rank  agent", "host subprocess"]
    {
        assert!(t.contains(want), "{want}: {t}");
    }
    // `play` refuses what `check` refuses
    let o = openswarm(&p, &["play", "range.toml"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
}

/// Docker answers here (the container path of `play` runs only then).
fn docker_up() -> bool {
    std::process::Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn a_world_that_depends_on_set_order_fails_play() {
    let s = Scratch::new("setorder");
    std::fs::write(
        s.0.join("setorder.py"),
        "from openswarm.world import World\n\n\nclass SetOrder(World):\n    name = 'set-order'\n\n    \
         def on_open(self, t):\n        names = {'alpha', 'beta', 'gamma', 'delta', 'epsilon', 'zeta', 'eta', 'theta'}\n        \
         self.eng.post('arena', 'order', ' '.join(names))\n",
    )
    .unwrap();
    let args = ["play", "setorder.py:SetOrder", "--agents", "2", "--seconds", "5", "--host-dev"];
    // a world file outside the catalog runs in a Docker container; it is imported on this host
    // only when asked for
    let o = openswarm(&s.0, &args[..6]);
    let t = text(&o);
    if docker_up() {
        assert!(t.contains("Docker container") && t.contains("determinism: FAIL"), "{t}");
    } else {
        assert!(!o.status.success() && t.contains("--host-dev"), "{t}");
    }
    let o = openswarm(&s.0, &args);
    let t = text(&o);
    assert_eq!(o.status.code(), Some(1), "{t}");
    assert!(
        t.contains("determinism: FAIL") && t.contains("hash order") && t.contains("\nfix: "),
        "{t}"
    );
    // the same world with the order pinned passes
    let fixed = std::fs::read_to_string(s.0.join("setorder.py"))
        .unwrap()
        .replace("join(names)", "join(sorted(names))");
    std::fs::write(s.0.join("setorder.py"), fixed).unwrap();
    let o = openswarm(&s.0, &args);
    assert!(o.status.success(), "{}", text(&o));
}

#[test]
fn blank_projects_play_and_unavailable_lab_ids_say_why() {
    let s = Scratch::new("blank");
    let o = openswarm(&s.0, &["new", "mine", "--blank"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = openswarm(&s.0.join("mine"), &["play", "--host-dev"]);
    let t = text(&o);
    assert!(o.status.success() && t.contains("determinism: PASS"), "{t}");
    if docker_up() {
        // the same world in its container: no network, read-only, unprivileged
        let o = openswarm(&s.0.join("mine"), &["play"]);
        let t = text(&o);
        assert!(
            o.status.success() && t.contains("Docker container") && t.contains("replay: PASS"),
            "{t}"
        );
    }

    let o = openswarm(&s.0, &["new", "coal", "--from-lab", "coal-v3-orch"]);
    let t = text(&o);
    assert!(!o.status.success() && t.contains("withheld") && t.contains("collaborator"), "{t}");
    assert!(!s.0.join("coal").exists(), "a refused project leaves nothing behind");
    let o = openswarm(&s.0, &["new", "x", "--from-lab", "mapnet-topo"]);
    assert!(text(&o).contains("choose one"), "{}", text(&o));

    // the old verb still plays
    let o = openswarm(&s.0, &["world", "test", "market", "--agents", "4", "--seconds", "10"]);
    assert!(o.status.success() && text(&o).contains("determinism: PASS"), "{}", text(&o));
}
