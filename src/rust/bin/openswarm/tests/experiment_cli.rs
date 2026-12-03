//! The experiment loop as commands (`src/docs/WORLD_UX.md`, slices 6 and 7), with `play` records
//! so no provider, sandbox or cloud is needed: `sweep` refuses an invalid arm before anything is
//! written and plays matched arms; `compare` labels a record lab-equivalent only from its verified
//! bytes (an edited lineage or record stays derived); `repeat` resolves the spec and world by
//! digest from the content store and ignores tampered recorded paths; a code mod flattens with
//! its base, records the base digest, builds in under a second and is refused past the bundle
//! limits. World programs run through `uv` from this checkout.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

/// A scratch directory of this test's own (and its own content store), removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "osw-experiment-cli-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d.canonicalize().unwrap())
    }

    fn cas(&self) -> PathBuf {
        self.0.join("cas")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn openswarm_with(dir: &Path, cas: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_openswarm"))
        .args(args)
        .current_dir(dir)
        .env("OPENSWARM_DEV_ROOT", repo_root())
        .env("OPENSWARM_CAS", cas)
        .env_remove("OPENSWARM_KEY_FILE")
        .output()
        .unwrap()
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

fn json(p: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

/// A recall-memory project from the lab's arm `board`, played short.
fn recall_project(s: &Scratch) -> PathBuf {
    let o = openswarm_with(
        &s.0,
        &s.cas(),
        &["new", "rec", "--from-lab", "recall-memory-10", "--arm", "board"],
    );
    assert!(o.status.success(), "{}", text(&o));
    s.0.join("rec")
}

#[test]
fn an_invalid_sweep_arm_is_refused_before_anything_and_valid_arms_play_with_matched_seeds() {
    let s = Scratch::new("sweep");
    let p = recall_project(&s);
    let run = |args: &[&str]| openswarm_with(&p, &s.cas(), args);

    // arms 2 and 4 break a knob's range, arms 3 and 4 world.teams against agents.count: every
    // invalid arm is named and nothing is made
    let o = run(&[
        "sweep",
        "--play",
        "--set",
        "world.teams=\"2x2\"",
        "--vary",
        "agents.count=[4, 6]",
        "--vary",
        "world.params.facts=[40, 100000]",
    ]);
    let t = text(&o);
    assert_eq!(o.status.code(), Some(1), "{t}");
    assert!(t.contains("3 of 4 arms are invalid; nothing was written, leased or run"), "{t}");
    let line = |n: usize| {
        t.lines().find(|l| l.contains(&format!("sweep arm {n} ("))).unwrap_or_default().to_string()
    };
    assert!(line(2).contains("world.params.facts = 100000) is invalid"), "{t}");
    assert!(line(3).contains("agents.count = 6") && line(3).contains("teams"), "{t}");
    assert!(line(1).is_empty() && !line(4).is_empty(), "{t}");
    assert!(!p.join("runs").exists(), "a refused sweep wrote {}", p.join("runs").display());

    // the same refusal from [[sweep]] tables in the spec
    let spec = std::fs::read_to_string(p.join("openswarm.toml")).unwrap();
    std::fs::write(
        p.join("bad.toml"),
        format!("{spec}\n[[sweep]]\nworld.params.facts = [40, 100000]\n"),
    )
    .unwrap();
    let o = run(&["sweep", "bad.toml", "--play"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    assert!(text(&o).contains("sweep arm 2 (world.params.facts = 100000) is invalid"));
    // and `run` never runs a sweep spec as one arm
    let o = run(&["run", "bad.toml"]);
    assert!(!o.status.success() && text(&o).contains("openswarm sweep"), "{}", text(&o));

    // valid arms play one after another; every arm plays the base's seed
    std::fs::write(
        p.join("openswarm.toml"),
        format!("{spec}\n[[sweep]]\nworld.params.facts = [20, 40]\n"),
    )
    .unwrap();
    let o = run(&["sweep", "--play", "--set", "world.duration_s=60", "--set", "agents.count=4"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("seeds matched: every arm plays world.seed = \"recall-memory\""), "{t}");
    let dir = std::fs::read_dir(p.join("runs/sweeps")).unwrap().next().unwrap().unwrap().path();
    let sweep = json(&dir.join("sweep.json"));
    let arms = sweep["arms"].as_array().unwrap();
    assert_eq!(arms.len(), 2);
    for a in arms {
        assert_eq!((a["status"].as_str(), &a["seed"]), (Some("ok"), &Value::from("recall-memory")));
        assert!(Path::new(a["record"].as_str().unwrap()).join("manifest.json").is_file());
    }
    // the arms side by side, each derived from the lab (60 s and 4 agents, not the lab's)
    let o = run(&["compare", dir.to_str().unwrap()]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("B - A") && t.contains("scripted (play)"), "{t}");
    assert!(t.contains("v1: derived from recall-memory-10 arm board"), "{t}");
    assert!(t.contains("world.params.facts 20 (lab 40)"), "{t}");
}

#[test]
fn compare_labels_from_verified_bytes_and_an_edited_lineage_or_record_is_derived() {
    let s = Scratch::new("compare");
    let p = recall_project(&s);
    let run = |args: &[&str]| openswarm_with(&p, &s.cas(), args);

    // the lab's declaration as it ran (scripted agents): lab-equivalent world and knobs
    let o = run(&["play", "--record", "lab"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = run(&["compare", "lab", "--lab"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("lab: lab-equivalent to recall-memory-10 arm board"), "{t}");
    assert!(t.contains("scripted (play)"), "{t}");
    // --lab: the lab's own measures, from the catalog's fixture, no money fields
    assert!(t.contains("beside lab recall-memory-10, arm board"), "{t}");
    assert!(t.contains("recall of facts another agent saw") && !t.contains("spend"), "{t}");

    // one knob changed: derived, the difference named
    let spec = std::fs::read_to_string(p.join("openswarm.toml")).unwrap();
    std::fs::write(p.join("openswarm.toml"), spec.replace("facts = 40", "facts = 20")).unwrap();
    let o = run(&["play", "--record", "mine"]);
    assert!(o.status.success(), "{}", text(&o));
    let o = run(&["compare", "lab", "mine"]);
    let t = text(&o);
    assert!(t.contains("mine: derived from recall-memory-10 arm board"), "{t}");
    assert!(t.contains("world.params.facts 20 (lab 40)"), "{t}");

    // the lineage file claims the lab's experiment either way: editing it changes nothing but the
    // record's verification, and an edited record is derived
    let lineage = p.join("mine/lineage.json");
    let mut l = json(&lineage);
    l["lineage"]["note"] = Value::from("I swear this is the lab's run");
    std::fs::write(&lineage, serde_json::to_vec(&l).unwrap()).unwrap();
    let t = text(&run(&["compare", "mine"]));
    assert!(t.contains("mine: derived") && t.contains("lineage.json changed"), "{t}");
    // putting the lab's knob back into the recorded config does not make it lab-equivalent
    let cfg = p.join("mine/config.json");
    let c = std::fs::read_to_string(&cfg).unwrap();
    std::fs::write(&cfg, c.replace("\"facts\":20", "\"facts\":40")).unwrap();
    let t = text(&run(&["compare", "mine", "--json"]));
    let v: Value = serde_json::from_str(t.lines().next().unwrap()).unwrap();
    assert_eq!(v["sides"][0]["label"], "derived", "{t}");
    assert!(v["sides"][0]["derived_because"][0].as_str().unwrap().contains("config.json changed"));
    // an edited lab-equivalent record is derived too
    let lab_lineage = p.join("lab/lineage.json");
    let text_l = std::fs::read_to_string(&lab_lineage).unwrap();
    std::fs::write(&lab_lineage, text_l.replace("board", "summary")).unwrap();
    let t = text(&run(&["compare", "lab"]));
    assert!(t.contains("lab: derived") && t.contains("does not verify"), "{t}");
}

#[test]
fn repeat_resolves_by_digest_and_ignores_a_tampered_recorded_path() {
    let s = Scratch::new("repeat");
    let o = openswarm_with(&s.0, &s.cas(), &["new", "stack", "--from-lab", "mapnet-topo-stack-m1"]);
    assert!(o.status.success(), "{}", text(&o));
    let p = s.0.join("stack");
    let run = |args: &[&str]| openswarm_with(&p, &s.cas(), args);
    let o = run(&["play", "--agents", "5", "--seconds", "30", "--record", "rec"]);
    assert!(o.status.success(), "{}", text(&o));
    let rec = p.join("rec");
    assert_eq!(
        json(&rec.join("manifest.json"))["world"]["bundle_sha256"],
        "4b9dd576a5f4ab6a40ff907883e17ce4172dcdcf9aea7f8b5d914122e103ba6d"
    );

    // tamper with every path the record holds: the recorded spec's world and the world record
    let evil = s.0.join("evil.py");
    std::fs::write(&evil, "raise SystemExit('the recorded path ran')\n").unwrap();
    let spec = std::fs::read_to_string(rec.join("spec.toml")).unwrap();
    let world_line = spec.lines().find(|l| l.contains("task.py:MapNet")).unwrap();
    std::fs::write(
        rec.join("spec.toml"),
        spec.replace(world_line, &format!("name = \"{}:Evil\"", evil.display())),
    )
    .unwrap();
    let mut w = json(&rec.join("world.json"));
    w["name"] = Value::from(format!("{}:Evil", evil.display()));
    w["argv"] = serde_json::json!(["python3", evil.display().to_string()]);
    std::fs::write(rec.join("world.json"), serde_json::to_vec(&w).unwrap()).unwrap();

    let o = run(&["repeat", "rec", "--plan"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("resolved by digest") && t.contains("not the same events"), "{t}");
    let made = std::fs::read_dir(p.join("runs/repeats")).unwrap().next().unwrap().unwrap().path();
    let rspec = std::fs::read_to_string(made.join("openswarm.toml")).unwrap();
    assert!(!rspec.contains("evil") && rspec.contains("task.py:MapNet"), "{rspec}");
    assert_eq!(json(&made.join("openswarm.lock"))["lineage"]["from"], "repeat");

    // the repeat itself: a new record from the stored spec and world; a scripted game repeats
    // exactly, so the scores agree
    let o = run(&["repeat", "rec", "--runs", "again"]);
    assert!(o.status.success(), "{}", text(&o));
    let again = std::fs::read_dir(p.join("again/repeats")).unwrap().next().unwrap().unwrap().path();
    assert_eq!(
        json(&again.join("play/final.json"))["scores"],
        json(&rec.join("final.json"))["scores"]
    );

    // a store that never saw the spec refuses: nothing is taken from the record's paths
    let o = openswarm_with(&p, &s.0.join("empty-cas"), &["repeat", "rec", "--plan"]);
    let t = text(&o);
    assert!(!o.status.success() && t.contains("not in this machine's content store"), "{t}");
}

#[test]
fn a_code_mod_flattens_with_its_base_records_its_lineage_and_is_refused_past_the_limits() {
    let s = Scratch::new("mod");
    let o = openswarm_with(&s.0, &s.cas(), &["new", "road-mod", "--from", "mapnet", "--code"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    let p = s.0.join("road-mod");
    let run = |args: &[&str]| openswarm_with(&p, &s.cas(), args);
    let py = std::fs::read_to_string(p.join("world/world.py")).unwrap();
    assert!(py.contains("from task import MapNet") && py.contains("class RoadMod(MapNet)"), "{py}");
    let lock = json(&p.join("openswarm.lock"));
    assert_eq!(lock["world"]["kind"], "mod");
    assert_eq!(lock["base"]["catalog"], "mapnet");
    assert_eq!(
        lock["base"]["bundle_sha256"],
        "4b9dd576a5f4ab6a40ff907883e17ce4172dcdcf9aea7f8b5d914122e103ba6d"
    );

    // a new knob: the mod's manifest extends the base's declaration
    let mpath = p.join("world/manifest.json");
    let mut m = json(&mpath);
    m["params"]["trustBonus"] = serde_json::json!({"type": "int", "default": 0, "min": 0,
        "max": 10, "doc": "points per trusted road"});
    std::fs::write(&mpath, serde_json::to_vec_pretty(&m).unwrap()).unwrap();
    std::fs::write(
        p.join("world/world.py"),
        py.replace("{**MapNet.defaults}", "{**MapNet.defaults, 'trustBonus': 0}"),
    )
    .unwrap();
    let t = text(&run(&["params"]));
    assert!(t.contains("trustBonus") && t.contains("inventedPenalty"), "{t}");

    let o = run(&["build"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    let b: Value = serde_json::from_str(t.lines().next().unwrap()).unwrap();
    assert_eq!((b["files"].as_u64(), b["base"]["catalog"].as_str()), (Some(2), Some("mapnet")));
    assert!(b["ms"].as_f64().unwrap() < 1000.0, "{t}");
    assert!(p.join("build/bundle.json").is_file());

    let o = run(&["play", "--host-dev", "--agents", "4", "--seconds", "30", "--record", "rec"]);
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("determinism: PASS") && t.contains("replay: PASS"), "{t}");
    let t = text(&run(&["compare", "rec"]));
    assert!(t.contains("rec: derived") && t.contains("no catalog world's pinned bundle"), "{t}");

    // a mod cannot redeclare a base knob
    let mut bad = m.clone();
    bad["params"]["inventedPenalty"] =
        serde_json::json!({"type": "int", "default": 1, "min": 0, "max": 9});
    std::fs::write(&mpath, serde_json::to_vec_pretty(&bad).unwrap()).unwrap();
    let t = text(&run(&["build"]));
    assert!(t.contains("redeclares the base's knob \"inventedPenalty\""), "{t}");
    std::fs::write(&mpath, serde_json::to_vec_pretty(&m).unwrap()).unwrap();

    // base + mod past the bundle's total limit: refused, nothing built
    let filler = format!("# {}\n", "x".repeat(60 << 10));
    for i in 0..9 {
        std::fs::write(p.join(format!("world/pad{i}.py")), &filler).unwrap();
    }
    std::fs::remove_file(p.join("build/bundle.json")).unwrap();
    let o = run(&["build"]);
    let t = text(&o);
    assert!(!o.status.success(), "{t}");
    assert!(t.contains("the flattened bundle (base mapnet + mod") && t.contains("refused"), "{t}");
    assert!(!p.join("build/bundle.json").exists());
    let o = run(&["check"]);
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
}
