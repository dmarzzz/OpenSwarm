//! `openswarm compare RUNS... [--lab]`: records side by side (WORLD_UX slice 6, S9).
//!
//! A side is a run directory (`openswarm run`), a native run that `run --on` kept in the project
//! (`runs/<id>/`, its export sealed by the export's own manifest; the run id alone also names it),
//! a play record (`play --record`, `sweep --play`), a sweep directory (each arm) or a directory of
//! runs. Each side is labelled twice:
//!
//! - **lab-equivalent or derived.** Lab-equivalent only when the world is the catalog's (a bundle
//!   whose digest is the catalog's `bundle` pin, or the family's built-in) and the record's
//!   declaration (seed, agents, duration, teams, budget, channels, and every knob with the declared
//!   defaults filled in) equals a lab arm's as the catalog declares it. It is computed from the
//!   record's own bytes, after every file is checked against the record's manifest; the lineage the
//!   project claims (`lineage.json`) is shown as a claim and never changes the label. A record that
//!   does not verify is derived.
//! - **model**: `mock`, `real` (the provider and model), or `scripted (play)`.
//!
//! Measures (from the record, nothing recomputed by a model): outcome and failures, replay,
//! standings (total, mean and top score), per-agent actions and refusals, edge 429s, raw model
//! usage (calls, input, output and cached tokens; no prices), and latency percentiles from the
//! performance extraction (`think_ms`, `model_rtt_ms`, the edge's `request_ms`). With two sides the
//! last column is the paired difference. `--lab` adds the lab's own measures for the experiment
//! (`lab experiment measures ID --json`, read-only, cached; or the catalog's fixture), with every
//! money field dropped.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

use crate::{catalog::Catalog, knobs};

/// What `compare` takes.
#[derive(Debug, Clone, Default)]
pub struct Opts {
    pub runs: Vec<PathBuf>,
    pub lab: bool,
    pub json: bool,
}

/// The most sides one comparison shows.
const MAX_SIDES: usize = 16;

/// A record to compare.
#[derive(Debug, Clone)]
pub struct Side {
    pub name: String,
    pub dir: PathBuf,
    /// Set when the side is a native run's export (`run --on`), not a record directory.
    pub native: Option<Native>,
}

impl Side {
    fn record(name: String, dir: PathBuf) -> Side {
        Side { name, dir, native: None }
    }
}

/// A native run as `run --on` keeps it in the project: `runs/<id>/export/` (the evidence export:
/// `manifest.json` seals every file; the run's witness, gateway and edge files under
/// `tree/var/lib/openswarm/<id>/`, its deployment and spec under
/// `tree/etc/openswarm/deployments/<id>/`) and `runs/<id>/lineage.json` (the project's claim).
#[derive(Debug, Clone)]
pub struct Native {
    export: PathBuf,
    run: PathBuf,
    deployment: PathBuf,
}

/// `dir` as a native run: `dir/export/` or `dir` itself an export.
pub fn native(dir: &Path) -> Option<Native> {
    let export = [dir.join("export"), dir.to_path_buf()]
        .into_iter()
        .find(|e| e.join("manifest.json").is_file() && e.join("acceptance.json").is_file())?
        .canonicalize()
        .ok()?;
    let m: Value = openswarm_record::read_json(&export.join("manifest.json")).ok()?;
    let id = m["run_id"].as_str()?;
    // the id names directories: refuse anything but a plain run id
    if id.is_empty() ||
        id.len() > 64 ||
        !id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return None;
    }
    let run = export.join("tree/var/lib/openswarm").join(id);
    let deployment = export.join("tree/etc/openswarm/deployments").join(id);
    run.join("witness").is_dir().then_some(Native { export, run, deployment })
}

impl Native {
    /// Where a record file's counterpart is in the export.
    fn path(&self, side: &Path, name: &str) -> PathBuf {
        match name {
            "config.json" | "final.json" | "replay.json" => self.run.join("witness").join(name),
            "spend.jsonl" => self.run.join("gateway/spend.jsonl"),
            "access.jsonl" => self.run.join("edge/access.jsonl"),
            "manifest.json" | "acceptance.json" => self.export.join(name),
            // the project's claim beside the export, never inside the sealed tree
            other => side.join(other),
        }
    }

    /// The world as the registration pinned it: the world recipes' bundle digest (the run's
    /// drive), else the spec's built-in name.
    fn world(&self, spec: &Value) -> Value {
        let helper = doc(&self.deployment, "helper.json");
        let bundle = helper["recipes"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|r| r["settings"]["bundle_sha256"].as_str().map(str::to_string));
        let name = spec["world"]["name"].clone();
        match bundle {
            Some(b) => json!({"name": name, "bundle_sha256": b}),
            None => json!({"name": name}),
        }
    }

    /// The registered spec (`spec.toml`), as JSON.
    fn spec(&self) -> Value {
        std::fs::read_to_string(self.deployment.join("spec.toml"))
            .ok()
            .and_then(|t| toml::from_str::<toml::Value>(&t).ok())
            .and_then(|t| serde_json::to_value(t).ok())
            .unwrap_or(Value::Null)
    }
}

/// A record directory: `openswarm run`'s or a play record.
fn is_record(d: &Path) -> bool {
    d.join("config.json").is_file() &&
        (d.join("final.json").is_file() || d.join("manifest.json").is_file())
}

/// One argument as a side: a record, a native run, or a run id under `runs/`.
fn side_of(a: &Path) -> Option<Side> {
    if is_record(a) {
        return Some(Side::record(short_name(a), a.to_path_buf()));
    }
    if let Some(n) = native(a) {
        return Some(Side { name: short_name(a), dir: a.to_path_buf(), native: Some(n) });
    }
    None
}

/// Expand the arguments into sides: a record, a native run (or its id), a sweep's arms, or the
/// records in a directory.
pub fn sides(args: &[PathBuf]) -> Result<Vec<Side>> {
    let mut out = Vec::new();
    for a in args {
        // a bare run id (`openswarm compare r1015-003437`) names runs/<id>
        let by_id = Path::new("runs").join(a);
        let a =
            if !a.exists() && a.components().count() == 1 && by_id.is_dir() { &by_id } else { a };
        if let Some(side) = side_of(a) {
            out.push(side);
        } else if a.join("sweep.json").is_file() {
            let s: Value = openswarm_record::read_json(&a.join("sweep.json"))?;
            for arm in s["arms"].as_array().into_iter().flatten() {
                let id = arm["arm"].as_str().unwrap_or("?");
                match arm["record"].as_str().and_then(|r| side_of(Path::new(r))) {
                    Some(side) => out.push(Side { name: id.into(), ..side }),
                    None => eprintln!("note: sweep arm {id} has no record ({})", arm["status"]),
                }
            }
        } else if a.is_dir() {
            let mut found: Vec<Side> = std::fs::read_dir(a)?
                .flatten()
                .map(|e| e.path())
                .filter_map(|p| side_of(&p).or_else(|| side_of(&p.join("play"))))
                .collect();
            found.sort_by(|x, y| x.dir.cmp(&y.dir));
            if found.is_empty() {
                bail!("{}: no run, play record or sweep here", a.display());
            }
            out.extend(found);
        } else {
            bail!(
                "{}: not a run directory, run id, play record or sweep{}",
                a.display(),
                if a.exists() { "" } else { " (no such file, and no runs/ entry by that id)" }
            );
        }
    }
    if out.len() > MAX_SIDES {
        eprintln!("note: {} records; the first {MAX_SIDES} are compared", out.len());
        out.truncate(MAX_SIDES);
    }
    Ok(out)
}

fn short_name(d: &Path) -> String {
    let n = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if n == "play" {
        d.parent().and_then(Path::file_name).map(|p| p.to_string_lossy().into_owned()).unwrap_or(n)
    } else {
        n
    }
}

/// The files the record's seal does not cover.
const UNSEALED: [&str; 4] = ["manifest.json", "report.md", "live", "collector.log"];

/// Check every file against the record's manifest: `Ok` or what differs.
pub fn verify(dir: &Path) -> std::result::Result<(), String> {
    verify_with(dir, &UNSEALED)
}

/// [`verify`] with the files the seal does not cover; digests compare with or without `sha256:`.
fn verify_with(dir: &Path, unsealed: &[&str]) -> std::result::Result<(), String> {
    let m: Value = openswarm_record::read_json(&dir.join("manifest.json"))
        .map_err(|_| "no readable manifest.json: the record is not sealed".to_string())?;
    let Some(sealed) = m["files"].as_object() else {
        return Err("the manifest lists no file digests".into());
    };
    let now = openswarm_record::publish::run_files(dir, unsealed).map_err(|e| e.to_string())?;
    let bare = |d: &str| d.trim_start_matches("sha256:").to_string();
    let mut diff = Vec::new();
    for (k, v) in sealed {
        match now.get(k) {
            Some(d) if Some(bare(d)) == v.as_str().map(bare) => {}
            Some(_) => diff.push(format!("{k} changed")),
            None => diff.push(format!("{k} is missing")),
        }
    }
    diff.extend(now.keys().filter(|k| !sealed.contains_key(*k)).map(|k| format!("{k} was added")));
    if diff.is_empty() {
        Ok(())
    } else {
        diff.truncate(4);
        Err(diff.join(", "))
    }
}

fn doc(dir: &Path, name: &str) -> Value {
    openswarm_record::read_json(&dir.join(name)).unwrap_or(Value::Null)
}

/// A declaration as `compare` matches it: the engine config's seed, agents, duration, teams,
/// budget and channels, and every knob with the declared defaults filled in.
fn declaration(cfg: &Value, schema: Option<&Value>) -> Map<String, Value> {
    let mut params: Map<String, Value> = schema
        .and_then(|s| s["params"].as_object())
        .map(|p| p.iter().map(|(k, d)| (k.clone(), d["default"].clone())).collect())
        .unwrap_or_default();
    if let Some(p) = cfg["params"].as_object() {
        params.extend(p.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    let mut d = Map::new();
    d.insert("world.seed".into(), cfg.get("seed").cloned().unwrap_or(json!(0)));
    d.insert("agents.count".into(), json!(cfg["agents"].as_array().map_or(0, Vec::len)));
    d.insert("world.duration_s".into(), json!(cfg["durationS"].as_f64()));
    d.insert("world.teams".into(), cfg.get("teams").cloned().unwrap_or(Value::Null));
    for k in ["budget", "channels"] {
        d.insert(format!("world.{k}"), cfg.get(k).cloned().unwrap_or(json!({})));
    }
    for (k, v) in params {
        d.insert(format!("world.params.{k}"), v);
    }
    d
}

/// The world a record ran, as the host recorded it: a built-in name, or a bundle digest.
#[derive(Debug, Clone, PartialEq)]
enum WorldId {
    Builtin(String),
    Bundle(String),
    Unknown(String),
}

fn world_id(world: &Value) -> WorldId {
    if let Some(d) = world["bundle_sha256"].as_str() {
        return WorldId::Bundle(d.trim_start_matches("sha256:").to_string());
    }
    match world["name"].as_str() {
        Some(n) if openswarm_record::world::BUILTIN.contains(&n) => WorldId::Builtin(n.into()),
        Some(n) => WorldId::Unknown(n.into()),
        None => WorldId::Unknown("?".into()),
    }
}

/// One lab arm as the catalog declares it.
struct LabArm {
    experiments: Vec<String>,
    family: String,
    arm: String,
    world: WorldId,
    decl: Map<String, Value>,
}

fn lab_arms(c: &Catalog) -> Vec<LabArm> {
    let mut out = Vec::new();
    for l in &c.lab {
        for (arm, rel) in &l.arms {
            let path = c.root.join(rel);
            let Ok(text) = crate::resolved::read_spec(&path) else { continue };
            let Ok(spec) = openswarm_proto::spec::SwarmSpec::from_toml(&text) else { continue };
            let Ok(w) = knobs::resolve(&spec.world.name, &crate::check::base_of(&path), Some(c))
            else {
                continue;
            };
            let world = match &w.kind {
                knobs::Kind::Builtin => WorldId::Builtin(w.name.clone()),
                knobs::Kind::Catalog(key) => match c.worlds.get(key).and_then(|x| x.bundle.clone())
                {
                    Some(pin) => WorldId::Bundle(pin),
                    None => WorldId::Unknown(format!("catalog world {key} has no bundle pin")),
                },
                knobs::Kind::File => continue,
            };
            let s = &spec.world;
            let mut cfg = json!({
                "seed": l.seed.clone().map(Value::String).or(s.seed.clone()).unwrap_or(json!(0)),
                "agents": vec![Value::Null; spec.agents.count as usize],
                "durationS": s.duration_s,
                "params": s.params, "budget": s.budget, "channels": s.channels,
            });
            if let Some(t) = &s.teams {
                cfg["teams"] = t.clone();
            }
            out.push(LabArm {
                experiments: l.experiments.clone(),
                family: l.family.clone(),
                arm: arm.clone(),
                world,
                decl: declaration(&cfg, w.schema.as_ref()),
            });
        }
    }
    out
}

/// The schema a record's knobs are filled from: the built-in's, or the catalog world's whose pin
/// is the record's bundle.
fn schema_for(id: &WorldId, c: Option<&Catalog>) -> Option<Value> {
    match id {
        WorldId::Builtin(n) => knobs::builtin_schema(n).cloned(),
        WorldId::Bundle(d) => {
            let c = c?;
            let (key, _) = c.worlds.iter().find(|(_, w)| w.bundle.as_deref() == Some(d))?;
            knobs::resolve(key, Path::new("/"), Some(c)).ok()?.schema
        }
        WorldId::Unknown(_) => None,
    }
}

/// The lab-equivalence verdict of one record.
#[derive(Debug, Clone)]
pub struct Equivalence {
    pub equivalent: bool,
    /// The experiments (and arm) whose declaration the record equals, or the nearest one.
    pub experiment: Option<(Vec<String>, String, String)>,
    /// Why derived: each difference.
    pub why: Vec<String>,
}

fn equivalence(
    verified: &std::result::Result<(), String>,
    world: &Value,
    cfg: &Value,
    claimed: Option<(&str, &str)>,
    c: Option<&Catalog>,
) -> Equivalence {
    let id = world_id(world);
    let mut e = Equivalence { equivalent: false, experiment: None, why: vec![] };
    if let Err(why) = verified {
        e.why.push(format!("the record does not verify ({why})"));
    }
    let Some(c) = c else {
        e.why.push("no catalog in this checkout".into());
        return e;
    };
    let decl = declaration(cfg, schema_for(&id, Some(c)).as_ref());
    let arms = lab_arms(c);
    let same_world: Vec<&LabArm> = arms.iter().filter(|a| a.world == id).collect();
    if same_world.is_empty() {
        e.why.push(match &id {
            WorldId::Bundle(d) => format!(
                "bundle {}... is no catalog world's pinned bundle (a code mod or an edited world)",
                &d[..12.min(d.len())]
            ),
            WorldId::Builtin(n) => {
                format!("no lab experiment in the catalog runs the built-in {n}")
            }
            WorldId::Unknown(n) => format!("the record names no bundle digest ({n})"),
        });
        return e;
    }
    let diffs = |a: &LabArm| -> Vec<String> {
        let keys: std::collections::BTreeSet<&String> = a.decl.keys().chain(decl.keys()).collect();
        keys.into_iter()
            .filter(|k| a.decl.get(*k) != decl.get(*k))
            .map(|k| {
                let show = |v: Option<&Value>| v.map_or("unset".to_string(), Value::to_string);
                format!("{k} {} (lab {})", show(decl.get(k)), show(a.decl.get(k)))
            })
            .collect()
    };
    if let Some(a) = same_world.iter().find(|a| diffs(a).is_empty()) {
        e.experiment = Some((a.experiments.clone(), a.arm.clone(), a.family.clone()));
        e.equivalent = e.why.is_empty();
        return e;
    }
    // derived: the nearest arm (the one the lineage names, if it runs this world), and the
    // differences
    let nearest = claimed
        .and_then(|(x, arm)| {
            same_world.iter().find(|a| a.experiments.iter().any(|y| y == x) && a.arm == arm)
        })
        .or_else(|| same_world.iter().min_by_key(|a| diffs(a).len()))
        .copied();
    if let Some(a) = nearest {
        e.experiment = Some((a.experiments.clone(), a.arm.clone(), a.family.clone()));
        e.why.extend(diffs(a));
    }
    e
}

/// The lab experiment and arm a lineage claims: its own, or the project's it was made from (a
/// sweep arm's or a repeat's lineage nests the project's).
fn claimed(l: &Value) -> Option<(String, String)> {
    let mut node = l;
    for _ in 0..4 {
        if let (Some(x), Some(a)) = (node["experiment"].as_str(), node["arm"].as_str()) &&
            node["from"] == "lab"
        {
            return Some((x.to_string(), a.to_string()));
        }
        node = &node["project"];
    }
    None
}

/// Nearest-rank percentile of sorted values.
fn pct(xs: &[f64], p: f64) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    let i = ((p * xs.len() as f64).ceil() as usize).clamp(1, xs.len()) - 1;
    Some(xs[i])
}

/// Everything compare says about one record.
pub fn measure(side: &Side, c: Option<&Catalog>) -> Value {
    let d = &side.dir;
    let nat = side.native.as_ref();
    let at = |name: &str| nat.map_or_else(|| d.join(name), |n| n.path(d, name));
    let read = |name: &str| openswarm_record::read_json(&at(name)).unwrap_or(Value::Null);
    let verified = match nat {
        Some(n) => verify_with(&n.export, &["manifest.json"]),
        None => verify(d),
    };
    let manifest = read("manifest.json");
    let cfg = read("config.json");
    let fin = read("final.json");
    let nat_spec = nat.map(Native::spec);
    let world = match (nat, &nat_spec) {
        (Some(n), Some(spec)) => n.world(spec),
        _ => read("world.json"),
    };
    let play = read("play.json");
    let lineage = read("lineage.json");
    let is_play = play.is_object();
    let claim = claimed(&lineage["lineage"]);
    let claimed_lab = claim.as_ref().map(|(x, a)| (x.as_str(), a.as_str()));
    let eq = equivalence(&verified, &world, &cfg, claimed_lab, c);

    // model: mock, real or scripted, from the record (the resolved plan / spec, and the calls)
    let plan = match &nat_spec {
        Some(spec) => json!({"spec": spec}),
        None => read("resolved-plan.json"),
    };
    let spend = openswarm_record::read_jsonl::<Value>(&at("spend.jsonl")).unwrap_or_default();
    let model = if is_play {
        "scripted (play)".to_string()
    } else {
        let mode = plan["spec"]["gateway"]["mode"].as_str().unwrap_or("");
        let client = plan["spec"]["agents"]["client"].as_str().unwrap_or("");
        let models: std::collections::BTreeSet<&str> =
            spend.iter().filter_map(|s| s["model"].as_str()).filter(|m| !m.is_empty()).collect();
        if client == "scripted" {
            "scripted".into()
        } else if mode == "mock" || spend.iter().any(|s| s["basis"] == "mock") {
            "mock".into()
        } else {
            let m = if models.is_empty() {
                plan["spec"]["agents"]["model"].as_str().unwrap_or("?").to_string()
            } else {
                models.into_iter().collect::<Vec<_>>().join("+")
            };
            format!("real ({mode} {m})")
        }
    };

    // where the agents ran: what tells a local prototype from a cloud run of the same spec
    let sandbox = if is_play {
        "none (play)".to_string()
    } else {
        match plan["spec"]["sandbox"]["kind"].as_str().unwrap_or(if nat.is_some() {
            "firecracker"
        } else {
            "?"
        }) {
            "docker" => "docker (prototype)".to_string(),
            k => k.to_string(),
        }
    };

    let scale = fin["scale"].as_f64().unwrap_or(1.0).max(1.0);
    let scores: Vec<f64> = fin["scores"]
        .as_object()
        .map(|m| m.values().filter_map(Value::as_f64).map(|s| s / scale).collect())
        .unwrap_or_default();
    let used: Vec<f64> = fin["actionsUsed"]
        .as_object()
        .map(|m| m.values().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    let refused: f64 = fin["actionsRefused"]
        .as_object()
        .map_or(0.0, |m| m.values().filter_map(Value::as_f64).sum());
    let mut sorted_used = used.clone();
    sorted_used.sort_by(f64::total_cmp);
    let access = openswarm_record::read_jsonl::<Value>(&at("access.jsonl")).unwrap_or_default();
    let tok = |k: &str| spend.iter().filter_map(|s| s[k].as_u64()).sum::<u64>();

    // latency samples from the run's records (the collector's extraction)
    let mut lat: BTreeMap<&str, Vec<f64>> = BTreeMap::new();
    if !is_play {
        for s in openswarm_collector::perf::extract(nat.map_or(d.as_path(), |n| &n.run)).samples {
            let name = match (s.metric.component, s.metric.metric) {
                ("agent", "think_ms") => "think_ms",
                ("gateway", "model_rtt_ms") => "model_rtt_ms",
                ("edge", "request_ms") => "edge_request_ms",
                _ => continue,
            };
            lat.entry(name).or_default().push(s.value.f());
        }
    }
    for v in lat.values_mut() {
        v.sort_by(f64::total_cmp);
    }
    let lat_of = |k: &str, p: f64| lat.get(k).and_then(|v| pct(v, p));

    let (ok, why, replay) = if is_play {
        let v = &play["verdicts"];
        (
            v["ok"].as_bool(),
            v["worldFailed"].as_str().map(str::to_string),
            Some(if v["replay"] == true && v["determinism"] == true {
                "match (2 seeds)".to_string()
            } else {
                format!("replay {}, determinism {}", v["replay"], v["determinism"])
            }),
        )
    } else {
        let r = read("replay.json");
        let replay =
            r["match"].as_bool().map(|m| if m { "match".into() } else { "MISMATCH".into() });
        if nat.is_some() {
            // the export's own verdict: execution ok and the export accepted (verify_native.py)
            let accepted = read("acceptance.json")["export_acceptance_passed"].as_bool();
            let ok = manifest["execution"]["ok"].as_bool().zip(accepted).map(|(a, b)| a && b);
            let why = manifest["execution"]["error"].as_str().map(str::to_string).or_else(|| {
                (accepted == Some(false)).then(|| "the export was not accepted".to_string())
            });
            (ok, why, replay)
        } else {
            (
                manifest["outcome"]["ok"].as_bool(),
                manifest["outcome"]["why"].as_str().map(str::to_string),
                replay,
            )
        }
    };
    let failures: Vec<String> = [
        why,
        manifest["stopErrors"]
            .as_array()
            .filter(|a| !a.is_empty())
            .map(|a| format!("{} stop errors", a.len())),
        verified.as_ref().err().map(|e| format!("record does not verify: {e}")),
    ]
    .into_iter()
    .flatten()
    .collect();

    json!({
        "side": side.name,
        "dir": d.display().to_string(),
        "kind": if is_play { "play" } else if nat.is_some() { "native run" } else { "run" },
        "verified": verified.is_ok(),
        "label": if eq.equivalent { "lab-equivalent" } else { "derived" },
        "lab": eq.experiment.as_ref().map(|(x, arm, fam)| json!({"experiments": x, "arm": arm, "family": fam})),
        "derived_because": eq.why,
        "lineage_claim": lineage.get("lineage").cloned().unwrap_or(Value::Null),
        "claimed_experiment": claim.as_ref().map(|(x, _)| x.clone()),
        "model": model,
        "sandbox": sandbox,
        "world": world["name"],
        "bundle_sha256": world["bundle_sha256"],
        "seed": cfg["seed"],
        "outcome_ok": ok,
        "closed": fin["closeReason"],
        "replay": replay,
        "failures": failures,
        "agents": cfg["agents"].as_array().map_or(0, Vec::len),
        "acted": used.iter().filter(|u| **u > 0.0).count(),
        "score_total": scores.iter().sum::<f64>(),
        "score_mean": if scores.is_empty() { Value::Null } else { json!(scores.iter().sum::<f64>() / scores.len() as f64) },
        "score_top": scores.iter().copied().fold(None, |m: Option<f64>, s| Some(m.map_or(s, |m| m.max(s)))),
        "actions": used.iter().sum::<f64>(),
        "actions_per_agent_min": sorted_used.first(),
        "actions_per_agent_p50": pct(&sorted_used, 0.5),
        "actions_per_agent_max": sorted_used.last(),
        "refused": refused,
        "edge_429": access.iter().filter(|a| a["status"] == 429).count(),
        "model_calls": spend.len(),
        "model_refused": spend.iter().filter(|s| s["basis"] == "refused").count(),
        "tokens_in": tok("input_tokens"),
        "tokens_out": tok("output_tokens"),
        "tokens_cached": tok("cached_tokens"),
        "think_ms_p50": lat_of("think_ms", 0.5),
        "think_ms_p95": lat_of("think_ms", 0.95),
        "model_rtt_ms_p50": lat_of("model_rtt_ms", 0.5),
        "model_rtt_ms_p95": lat_of("model_rtt_ms", 0.95),
        "edge_request_ms_p50": lat_of("edge_request_ms", 0.5),
        "edge_request_ms_p95": lat_of("edge_request_ms", 0.95),
    })
}

/// The rows of the table: (label, key, numeric?).
const ROWS: &[(&str, &str, bool)] = &[
    ("outcome ok", "outcome_ok", false),
    ("closed", "closed", false),
    ("replay", "replay", false),
    ("seed", "seed", false),
    ("agents (acted)", "agents", true),
    ("score: total", "score_total", true),
    ("score: mean per agent", "score_mean", true),
    ("score: top agent", "score_top", true),
    ("actions accepted", "actions", true),
    ("actions per agent: min", "actions_per_agent_min", true),
    ("actions per agent: p50", "actions_per_agent_p50", true),
    ("actions per agent: max", "actions_per_agent_max", true),
    ("world refusals", "refused", true),
    ("edge 429s", "edge_429", true),
    ("model calls", "model_calls", true),
    ("model calls refused", "model_refused", true),
    ("tokens in", "tokens_in", true),
    ("tokens out", "tokens_out", true),
    ("tokens cached", "tokens_cached", true),
    ("think_ms p50", "think_ms_p50", true),
    ("think_ms p95", "think_ms_p95", true),
    ("model_rtt_ms p50", "model_rtt_ms_p50", true),
    ("model_rtt_ms p95", "model_rtt_ms_p95", true),
    ("edge request_ms p50", "edge_request_ms_p50", true),
    ("edge request_ms p95", "edge_request_ms_p95", true),
];

fn cell(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            Some(f) => format!("{f:.2}"),
            None => n.to_string(),
        },
        other => other.to_string(),
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}~", s.chars().take(n - 1).collect::<String>())
    }
}

/// The table, one column per side (and the paired difference for two sides).
pub fn table(ms: &[Value]) -> String {
    let w = 22usize;
    let mut o = String::new();
    let pair = ms.len() == 2;
    let head = |o: &mut String, label: &str, cells: Vec<String>, extra: Option<String>| {
        o.push_str(&format!("{label:<26}"));
        for c in cells {
            o.push_str(&format!(" {:>w$}", clip(&c, w)));
        }
        if let Some(x) = extra {
            o.push_str(&format!(" {:>10}", clip(&x, 10)));
        }
        o.push('\n');
    };
    head(&mut o, "", ms.iter().map(|m| cell(&m["side"])).collect(), pair.then(|| "B - A".into()));
    head(&mut o, "label", ms.iter().map(|m| cell(&m["label"])).collect(), pair.then(String::new));
    head(&mut o, "model", ms.iter().map(|m| cell(&m["model"])).collect(), pair.then(String::new));
    head(
        &mut o,
        "sandbox",
        ms.iter().map(|m| cell(&m["sandbox"])).collect(),
        pair.then(String::new),
    );
    for (label, key, numeric) in ROWS {
        let mut cells: Vec<String> = ms.iter().map(|m| cell(&m[*key])).collect();
        if *key == "agents" {
            cells = ms
                .iter()
                .map(|m| format!("{} ({})", cell(&m["agents"]), cell(&m["acted"])))
                .collect();
        }
        if cells.iter().all(|c| c == "-") {
            continue;
        }
        let diff = (pair && *numeric)
            .then(|| match (ms[0][*key].as_f64(), ms[1][*key].as_f64()) {
                (Some(a), Some(b)) => cell(&json!(b - a)),
                _ => "-".into(),
            })
            .or(pair.then(String::new));
        head(&mut o, label, cells, diff);
    }
    o
}

/// The lab's measures for an experiment: the catalog's fixture, the local cache, or
/// `lab experiment measures ID --json` (read-only; cached). Money fields are dropped.
pub fn lab_measures(c: &Catalog, family: &str, id: &str) -> Result<(Value, String)> {
    fn strip(v: Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(
                m.into_iter()
                    .filter(|(k, _)| {
                        let k = k.to_ascii_lowercase();
                        !(k.contains("usd") || k.contains("spend") || k.contains("cost"))
                    })
                    .map(|(k, v)| (k, strip(v)))
                    .collect(),
            ),
            Value::Array(a) => Value::Array(a.into_iter().map(strip).collect()),
            v => v,
        }
    }
    if !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        bail!("{id:?} is not a lab experiment id");
    }
    let fixture = c.root.join(family).join("lab-measures").join(format!("{id}.json"));
    if fixture.is_file() {
        return Ok((
            strip(openswarm_record::read_json(&fixture)?),
            format!("fixture {}", fixture.display()),
        ));
    }
    let cache = crate::cas::root().map(|r| r.join("lab").join(format!("{id}.json")));
    if let Some(p) = cache.as_ref().filter(|p| p.is_file()) {
        return Ok((strip(openswarm_record::read_json(p)?), format!("cache {}", p.display())));
    }
    let lab = std::env::var_os("OPENSWARM_LAB_BIN")
        .map(PathBuf::from)
        .or_else(|| openswarm_record::world::which("lab"));
    let Some(lab) = lab else {
        bail!("no fixture for {id} and no `lab` CLI on PATH (lab join, then compare --lab again)");
    };
    let mut child = std::process::Command::new(&lab)
        .args(["experiment", "measures", id, "--json"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let t0 = Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if t0.elapsed().as_secs() > 30 {
            let _ = child.kill();
            let _ = child.wait();
            bail!("lab experiment measures {id} took over 30 s");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let out = child.wait_with_output()?;
    if !out.status.success() || out.stdout.len() > 4 << 20 {
        bail!("lab experiment measures {id} --json failed ({})", out.status);
    }
    let v = strip(serde_json::from_slice(&out.stdout)?);
    if let Some(p) = &cache {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(p, serde_json::to_vec_pretty(&v)?);
    }
    Ok((v, format!("lab CLI ({})", lab.display())))
}

/// Lab measures already fetched in this comparison, by experiment id (one call per id).
type LabMemo = BTreeMap<String, std::result::Result<(Value, String), String>>;

fn lab_section(c: &Catalog, m: &Value, memo: &mut LabMemo) -> String {
    let side = cell(&m["side"]);
    let lab = &m["lab"];
    let (Some(exps), Some(arm), Some(family)) =
        (lab["experiments"].as_array(), lab["arm"].as_str(), lab["family"].as_str())
    else {
        return format!("{side}: no lab experiment runs this world\n");
    };
    // the lineage names the experiment the project started from; otherwise the catalog's first
    let claim = m["claimed_experiment"].as_str();
    let id = claim
        .filter(|c| exps.iter().any(|e| e == c))
        .or_else(|| exps.first().and_then(Value::as_str))
        .unwrap_or("?");
    let mut o = format!(
        "{side} ({}) beside lab {id}, arm {arm}{}:\n",
        cell(&m["label"]),
        if m["label"] == "derived" {
            "; the result is DERIVED, not the lab's experiment"
        } else {
            ""
        }
    );
    let got = memo
        .entry(id.to_string())
        .or_insert_with(|| lab_measures(c, family, id).map_err(|e| format!("{e:#}")))
        .clone();
    match got {
        Ok((v, source)) => {
            let a = v["arms"].as_array().and_then(|a| a.iter().find(|x| x["arm"] == arm));
            match a {
                Some(a) => {
                    o.push_str(&format!(
                        "  lab: {} runs, {} valid ({source}); means over valid runs:\n",
                        cell(&a["runs"]),
                        cell(&a["valid"])
                    ));
                    for (k, s) in a["measures"].as_object().into_iter().flatten().take(12) {
                        o.push_str(&format!(
                            "    {k:<36} {} (n {}, min {}, max {})\n",
                            cell(&s["mean"]),
                            cell(&s["n"]),
                            cell(&s["min"]),
                            cell(&s["max"])
                        ));
                    }
                }
                None => o.push_str(&format!("  lab: no arm {arm} in {id}'s measures ({source})\n")),
            }
        }
        Err(e) => o.push_str(&format!("  lab: measures unavailable: {e}\n")),
    }
    o.push_str(
        "  note: the lab's measures come from its scorer; the table above is this record's own\n",
    );
    o
}

/// `openswarm compare`.
pub fn run(o: &Opts) -> Result<i32> {
    let t0 = Instant::now();
    let args = if o.runs.is_empty() { vec![PathBuf::from("runs")] } else { o.runs.clone() };
    let sides = sides(&args)?;
    let catalog = knobs::catalog().ok().flatten();
    let ms: Vec<Value> = sides.iter().map(|s| measure(s, catalog.as_ref())).collect();
    if o.json {
        println!(
            "{}",
            serde_json::to_string(&json!({"schema": "openswarm.compare/1", "sides": ms}))?
        );
        return Ok(0);
    }
    print!("{}", table(&ms));
    println!();
    for m in &ms {
        let lab = &m["lab"];
        let claim = m["claimed_experiment"].as_str();
        let which = lab["experiments"]
            .as_array()
            .map(|x| {
                let mut ids: Vec<&str> = x.iter().filter_map(Value::as_str).collect();
                // the experiment the lineage names first, when it is one of them
                ids.sort_by_key(|id| Some(*id) != claim);
                let more = ids.len().saturating_sub(3);
                format!(
                    "{}{} arm {}",
                    ids.into_iter().take(3).collect::<Vec<_>>().join(", "),
                    if more > 0 { format!(" (+{more} more)") } else { String::new() },
                    lab["arm"].as_str().unwrap_or("?")
                )
            })
            .unwrap_or_default();
        if m["label"] == "lab-equivalent" {
            println!(
                "{}: lab-equivalent to {which}: the catalog's bundle pin and the lab's declaration, from the verified record",
                cell(&m["side"])
            );
        } else {
            let why: Vec<String> = m["derived_because"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .take(6)
                .map(str::to_string)
                .collect();
            println!(
                "{}: derived{}: {}",
                cell(&m["side"]),
                if which.is_empty() { String::new() } else { format!(" from {which}") },
                why.join("; ")
            );
        }
        if let Some(l) = m["lineage_claim"].as_object() {
            println!(
                "  lineage (the project's claim, not used for the label): {}",
                Value::Object(l.clone())
            );
        }
        for f in m["failures"].as_array().into_iter().flatten() {
            println!("  failure: {}", cell(f));
        }
    }
    if ms.iter().any(|m| m["kind"] == "play") {
        println!(
            "play records: scripted agents on a simulated clock: no model, no latency, no tokens"
        );
    }
    if o.lab {
        println!();
        match &catalog {
            Some(c) => {
                let mut memo = LabMemo::new();
                ms.iter().for_each(|m| print!("{}", lab_section(c, m, &mut memo)));
            }
            None => println!("--lab: no catalog in this checkout"),
        }
    }
    eprintln!("compare: {} records in {} ms", ms.len(), t0.elapsed().as_millis());
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A native export as `run --on` keeps it: `runs/<id>/export/` sealed by its manifest.
    fn native_run(root: &Path, id: &str) -> PathBuf {
        let run = root.join("runs").join(id);
        let e = run.join("export");
        let w = e.join("tree/var/lib/openswarm").join(id);
        let dep = e.join("tree/etc/openswarm/deployments").join(id);
        let put = |p: PathBuf, body: &str| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        put(
            w.join("witness/config.json"),
            r#"{"seed":"map-1","agents":["agent-1","agent-2"],"durationS":60.0,"params":{}}"#,
        );
        put(
            w.join("witness/final.json"),
            r#"{"scores":{"agent-1":2,"agent-2":1},"actionsUsed":{"agent-1":3,"agent-2":0},"closeReason":"time"}"#,
        );
        put(w.join("witness/replay.json"), r#"{"match":true}"#);
        put(
            w.join("gateway/spend.jsonl"),
            "{\"model\":\"gpt-x\",\"basis\":\"usage\",\"input_tokens\":5}\n",
        );
        put(dep.join("helper.json"), r#"{"recipes":[{"settings":{"bundle_sha256":"ab"}}]}"#);
        put(
            dep.join("spec.toml"),
            "name = \"t\"\n[world]\nname = \"/x/task.py:MapNet\"\n[agents]\ncount = 2\nclient = \"nanocodex\"\nmodel = \"gpt-x\"\n[gateway]\nmode = \"openai\"\n",
        );
        put(e.join("acceptance.json"), r#"{"export_acceptance_passed":true}"#);
        let files = openswarm_record::publish::run_files(&e, &[]).unwrap();
        let files: Map<String, Value> =
            files.into_iter().map(|(k, v)| (k, json!(v.trim_start_matches("sha256:")))).collect();
        put(
            e.join("manifest.json"),
            &json!({"run_id": id, "execution": {"ok": true, "error": null}, "files": files})
                .to_string(),
        );
        run
    }

    #[test]
    fn a_native_run_kept_by_run_on_is_compared_and_tampering_is_caught() {
        let root = std::env::temp_dir().join(format!("osw-compare-native-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let run = native_run(&root, "r1015-000001");
        let found = sides(&[root.join("runs")]).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].native.is_some());
        let m = measure(&found[0], None);
        assert_eq!(m["kind"], "native run");
        assert_eq!(m["verified"], true, "{m}");
        assert_eq!(m["model"], "real (openai gpt-x)");
        assert_eq!(m["replay"], "match");
        assert_eq!(m["outcome_ok"], true);
        assert_eq!(m["agents"], 2);
        assert_eq!(m["bundle_sha256"], "ab");
        std::fs::write(
            run.join("export/tree/var/lib/openswarm/r1015-000001/witness/final.json"),
            r#"{"scores":{"agent-1":99}}"#,
        )
        .unwrap();
        let m = measure(&sides(&[run]).unwrap()[0], None);
        assert_eq!(m["verified"], false);
        assert_eq!(m["label"], "derived");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_declaration_fills_defaults_so_an_explicit_default_equals_an_omitted_one() {
        let schema = json!({"params": {"k": {"default": 1}, "m": {"default": "x"}}});
        let a = declaration(
            &json!({"seed": 7, "agents": ["a", "b"], "durationS": 60.0}),
            Some(&schema),
        );
        let b = declaration(
            &json!({"seed": 7, "agents": ["a", "b"], "durationS": 60.0, "params": {"k": 1}}),
            Some(&schema),
        );
        assert_eq!(a, b);
        let c = declaration(
            &json!({"seed": 7, "agents": ["a", "b"], "durationS": 60.0, "params": {"k": 4}}),
            Some(&schema),
        );
        assert_ne!(a, c);
        assert_eq!(c["world.params.k"], 4);
    }

    #[test]
    fn the_table_pairs_two_sides() {
        let a = json!({"side": "A", "label": "derived", "model": "mock", "score_total": 10, "agents": 2, "acted": 2});
        let b = json!({"side": "B", "label": "lab-equivalent", "model": "mock", "score_total": 14, "agents": 2, "acted": 1});
        let t = table(&[a, b]);
        assert!(t.contains("B - A") && t.contains("lab-equivalent"), "{t}");
        let line = t.lines().find(|l| l.starts_with("score: total")).unwrap();
        assert!(line.trim_end().ends_with('4'), "{line}");
    }
}
