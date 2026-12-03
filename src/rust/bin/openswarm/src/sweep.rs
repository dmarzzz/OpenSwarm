//! `openswarm sweep [SPEC]`: the arms of an experiment from one spec, every arm validated before
//! anything is written, leased or run (WORLD_UX slice 6).
//!
//! A spec declares its arms in `[[sweep]]` tables; each table is a grid whose leaves are lists of
//! values, and the arms are the union of the grids' products:
//!
//! ```toml
//! [[sweep]]
//! world.params.inventedPenalty = [1, 4]
//! agents.count = [25, 50]
//! ```
//!
//! (`--vary KEY=JSON_LIST` instead of the tables; `--set KEY=JSON` in every arm.) Seeds are
//! matched by default: every arm plays the base spec's `world.seed` (the resolver's default when
//! it names none), so arms differ only in what the sweep varies. `--seeds JSON_LIST` repeats every
//! arm once per seed, the same seeds for every arm. Every arm goes through the shared resolver
//! (`resolved::resolve`: knob types and ranges, `world.teams` against `agents.count`) and the
//! world's bundle limits; one invalid arm refuses the sweep, naming every invalid arm, before any
//! file, lease or run. Then the arms run one after another through `openswarm run` (or `--play`:
//! scripted agents, no provider or sandbox), each failure kept beside the others in
//! `sweep.json`. `--out DIR` only writes the arm specs (what `src/worlds/sweep.py` did).
//! `run`, `check` and `plan` read a spec with `[[sweep]]` tables as its base arm; `run` refuses
//! one, so a sweep is never silently run as one arm.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{bail, Context as _, Result};
use serde_json::{json, Map, Value};

use crate::{check, knobs, resolved};

/// The most arms one sweep expands to.
pub const MAX_ARMS: usize = 1000;

/// What `sweep` takes.
#[derive(Debug, Clone, Default)]
pub struct Opts {
    pub spec: Option<PathBuf>,
    pub vary: Vec<String>,
    pub set: Vec<String>,
    pub seeds: Option<String>,
    pub plan: bool,
    pub out: Option<PathBuf>,
    pub play: bool,
    pub host_dev: bool,
    pub runs: PathBuf,
    pub profile: Option<resolved::Profile>,
    /// Run every arm with `run --on TARGET`, one after another, on one lease.
    pub on: Option<String>,
    /// With `on`: the lease's time to live.
    pub ttl: Option<String>,
}

/// One arm: its settings, its seed and its spec as data.
#[derive(Debug, Clone)]
pub struct Arm {
    /// `v1`, `v2`, ...
    pub id: String,
    pub settings: Vec<(String, Value)>,
    /// The seed this arm plays (as resolved).
    pub seed: Value,
    /// The arm's spec as JSON data (TOML-shaped).
    pub doc: Value,
}

impl Arm {
    pub fn label(&self) -> String {
        if self.settings.is_empty() {
            return "the base spec".into();
        }
        self.settings.iter().map(|(k, v)| format!("{k} = {v}")).collect::<Vec<_>>().join(", ")
    }
}

/// Split a spec's text into the base spec (its `[[sweep]]` tables removed, comments kept where
/// the text allows) and the sweep tables. Text that does not parse is returned unchanged, so the
/// spec parser reports its error.
pub fn strip(text: &str) -> (String, Vec<toml::Table>) {
    let Ok(mut doc) = text.parse::<toml::Table>() else { return (text.to_string(), vec![]) };
    let Some(sweep) = doc.remove("sweep") else { return (text.to_string(), vec![]) };
    let tables: Vec<toml::Table> = match sweep {
        toml::Value::Array(a) => a
            .into_iter()
            .filter_map(|v| match v {
                toml::Value::Table(t) => Some(t),
                _ => None,
            })
            .collect(),
        toml::Value::Table(t) => vec![t],
        _ => vec![],
    };
    // drop the `[[sweep]]` sections line by line; keep the result only if it means the same spec
    let mut out = String::new();
    let mut skipping = false;
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with('[') {
            let header = t.trim_end();
            skipping = header.starts_with("[[sweep]]") ||
                header.starts_with("[sweep]") ||
                header.starts_with("[sweep.");
        }
        if !skipping {
            out.push_str(line);
            out.push('\n');
        }
    }
    match out.parse::<toml::Table>() {
        Ok(t) if t == doc => (out, tables),
        _ => (toml::to_string(&doc).unwrap_or_else(|_| text.to_string()), tables),
    }
}

/// Whether the spec at `path` declares `[[sweep]]` tables (`run` refuses it: the arms are
/// `openswarm sweep`'s).
pub fn declared(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|t| !strip(&t).1.is_empty())
}

/// The axes of one `[[sweep]]` table: every leaf list under its dotted path.
fn axes(t: &toml::Table, prefix: &str, out: &mut Vec<(String, Vec<Value>)>) -> Result<()> {
    for (k, v) in t {
        let key = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
        match v {
            toml::Value::Table(inner) => axes(inner, &key, out)?,
            toml::Value::Array(values) if !values.is_empty() => {
                out.push((key, values.iter().map(|x| json!(x)).collect()));
            }
            _ => bail!(
                "[[sweep]] {key}: the values are a non-empty list, e.g. {key} = [1, 2] (a list-valued knob: a list of lists)"
            ),
        }
    }
    Ok(())
}

fn parse_pair(text: &str, many: bool) -> Result<(String, Vec<Value>)> {
    let Some((key, raw)) = text.split_once('=').filter(|(k, _)| !k.is_empty()) else {
        bail!("expected KEY=JSON, got {text:?}");
    };
    let value = match serde_json::from_str::<Value>(raw) {
        Ok(v) => v,
        Err(_) if !many => Value::String(raw.to_string()),
        Err(_) => bail!("{key}: the values are a JSON list, e.g. '[1, 2]'"),
    };
    if many {
        match value {
            Value::Array(a) if !a.is_empty() => Ok((key.into(), a)),
            _ => bail!("{key}: the values are a non-empty JSON list"),
        }
    } else {
        Ok((key.into(), vec![value]))
    }
}

/// Set a dotted path in a TOML-shaped JSON document.
fn put(doc: &mut Value, path: &str, value: Value) -> Result<()> {
    if value.is_null() {
        bail!("{path}: TOML has no null");
    }
    let keys: Vec<&str> = path.split('.').collect();
    let mut node = doc;
    for k in &keys[..keys.len() - 1] {
        if node.get(*k).is_none() {
            node[*k] = json!({});
        }
        node = node
            .get_mut(*k)
            .filter(|n| n.is_object())
            .with_context(|| format!("{path}: {k} is not a table"))?;
    }
    node[keys[keys.len() - 1]] = value;
    Ok(())
}

fn product(grid: &[(String, Vec<Value>)]) -> Vec<Vec<(String, Value)>> {
    let mut out: Vec<Vec<(String, Value)>> = vec![vec![]];
    for (k, values) in grid {
        out = out
            .into_iter()
            .flat_map(|prefix| {
                values.iter().map(move |v| {
                    let mut p = prefix.clone();
                    p.push((k.clone(), v.clone()));
                    p
                })
            })
            .collect();
    }
    out
}

/// The arms of `base` (TOML-shaped JSON) for the grids, fixed settings and seeds. Names get
/// `-vN` (and the seed index with `--seeds`); every arm keeps the base's seed unless varied.
pub fn expand(
    base: &Value,
    grids: &[Vec<(String, Vec<Value>)>],
    sets: &[(String, Value)],
    seeds: Option<&[Value]>,
) -> Result<Vec<Arm>> {
    let mut combos: Vec<Vec<(String, Value)>> = Vec::new();
    for g in grids {
        let n: usize = g.iter().map(|(_, v)| v.len()).product();
        if combos.len() + n > MAX_ARMS {
            bail!("the sweep has over {MAX_ARMS} arms; split it");
        }
        combos.extend(product(g));
    }
    if combos.is_empty() {
        combos.push(vec![]);
    }
    let varies_seed = combos.iter().flatten().any(|(k, _)| k == "world.seed");
    if varies_seed && seeds.is_some() {
        bail!("the sweep varies world.seed and --seeds repeats every arm per seed: choose one");
    }
    let seed_list: Vec<Option<Value>> = match seeds {
        Some(s) if !s.is_empty() => s.iter().cloned().map(Some).collect(),
        Some(_) => bail!("--seeds: a non-empty JSON list"),
        None => vec![None],
    };
    if combos.len() * seed_list.len() > MAX_ARMS {
        bail!("the sweep has over {MAX_ARMS} arms; split it");
    }
    let name = base["name"].as_str().unwrap_or("sweep").to_string();
    let mut arms = Vec::new();
    for (i, combo) in combos.iter().enumerate() {
        for (j, seed) in seed_list.iter().enumerate() {
            let mut doc = base.clone();
            let mut settings: Vec<(String, Value)> = sets.to_vec();
            settings.extend(combo.iter().cloned());
            if let Some(s) = seed {
                settings.push(("world.seed".into(), s.clone()));
            }
            for (k, v) in &settings {
                put(&mut doc, k, v.clone())?;
            }
            let id = if seed_list.len() > 1 {
                format!("v{}s{}", i + 1, j + 1)
            } else {
                format!("v{}", i + 1)
            };
            let suffix = format!("-{id}");
            let mut n = name.clone();
            n.truncate(48usize.saturating_sub(suffix.len()));
            doc["name"] = json!(format!("{}{suffix}", n.trim_end_matches('-')));
            let seed = doc["world"]["seed"].clone();
            arms.push(Arm { id, settings, seed, doc });
        }
    }
    Ok(arms)
}

/// An arm's spec text: the base's header comments, a line naming the arm, then the TOML.
fn arm_text(arm: &Arm, header: &[&str], base_name: &str) -> Result<String> {
    let t = toml::Value::try_from(&arm.doc).context("the arm as TOML")?;
    let mut s: String = header.iter().map(|l| format!("{l}\n")).collect();
    s.push_str(&format!(
        "# Variant {} of {base_name} (openswarm sweep): {}\n",
        arm.id,
        arm.label()
    ));
    s.push_str(&toml::to_string(&t)?);
    Ok(s)
}

/// A world path the arm names relative to the base spec, made absolute (arms live elsewhere).
fn rebase(doc: &mut Value, spec_dir: &Path) {
    let Some(name) = doc["world"]["name"].as_str() else { return };
    if openswarm_record::world::BUILTIN.contains(&name) {
        return;
    }
    if let Some((file, class)) = name.rsplit_once(':') &&
        let Ok(abs) = spec_dir.join(file).canonicalize()
    {
        doc["world"]["name"] = json!(format!("{}:{class}", abs.display()));
    }
}

/// Validate every arm with the shared resolver and the world's bundle limits; the errors of
/// every invalid arm, in order.
pub fn validate(
    arms: &mut [Arm],
    spec_dir: &Path,
    profile: Option<resolved::Profile>,
) -> Vec<(String, String, String)> {
    let mut bad = Vec::new();
    let catalog = knobs::catalog().ok().flatten();
    let mut packed: std::collections::BTreeMap<String, Option<String>> = Default::default();
    for arm in arms.iter_mut() {
        let text = match toml::Value::try_from(&arm.doc).and_then(|t| toml::to_string(&t)) {
            Ok(t) => t,
            Err(e) => {
                bad.push((arm.id.clone(), arm.label(), format!("not TOML: {e}")));
                continue;
            }
        };
        let r = openswarm_proto::spec::SwarmSpec::from_toml(&text)
            .map_err(anyhow::Error::msg)
            .and_then(|spec| {
                let p = profile.unwrap_or_else(|| resolved::Profile::for_spec(&spec));
                resolved::resolve(&spec, spec_dir, p)
            });
        match r {
            Ok(plan) => {
                arm.seed = plan.spec.world.seed.clone().unwrap_or(Value::Null);
                // the bundle limits, once per world the sweep names
                let w = plan.spec.world.name.clone();
                let err = packed
                    .entry(w.clone())
                    .or_insert_with(|| {
                        let k = knobs::resolve(&w, spec_dir, catalog.as_ref()).ok()?;
                        let dir = k.dir()?;
                        crate::project::pack(dir)
                            .err()
                            .map(|e| format!("the world bundle of {}: {e:#}", dir.display()))
                    })
                    .clone();
                if let Some(e) = err {
                    bad.push((arm.id.clone(), arm.label(), e));
                }
            }
            Err(e) => bad.push((arm.id.clone(), arm.label(), format!("{e:#}"))),
        }
    }
    bad
}

/// The seeds line for the plan.
fn seeds_line(arms: &[Arm], seeds_given: bool) -> String {
    let distinct: std::collections::BTreeSet<String> =
        arms.iter().map(|a| a.seed.to_string()).collect();
    if seeds_given {
        format!(
            "seeds matched across arms: every arm plays each of {}",
            distinct.into_iter().collect::<Vec<_>>().join(", ")
        )
    } else if distinct.len() == 1 {
        format!(
            "seeds matched: every arm plays world.seed = {}",
            distinct.into_iter().next().unwrap_or_default()
        )
    } else {
        "seeds vary with the arm (the sweep varies world.seed)".into()
    }
}

fn list_dir(p: &Path) -> std::collections::BTreeSet<PathBuf> {
    std::fs::read_dir(p).map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default()
}

/// The lock beside an arm: the project's, with the sweep and arm added to its lineage.
fn arm_lock(spec: &Path, sweep: &str, arm: &Arm) -> Option<Value> {
    let mut lock = crate::project::read_lock(&check::base_of(spec))?;
    let settings: Map<String, Value> =
        arm.settings.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    let parent = lock["lineage"].clone();
    lock["lineage"] = json!({"from": "sweep", "sweep": sweep, "arm": arm.id,
        "settings": settings, "seed": arm.seed, "project": parent});
    Some(lock)
}

/// `openswarm sweep`.
pub fn run(o: &Opts) -> Result<i32> {
    let t0 = Instant::now();
    let path = check::spec_path(o.spec.clone())?;
    let raw = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    let (base_text, tables) = strip(&raw);
    let base_doc: toml::Table = base_text.parse().map_err(|e| {
        anyhow::anyhow!("{}: {e}\nfix: openswarm check {}", path.display(), path.display())
    })?;
    let base = json!(base_doc);
    let header: Vec<&str> = raw.lines().take_while(|l| l.starts_with('#')).collect();
    let mut grids = Vec::new();
    if o.vary.is_empty() {
        for t in &tables {
            let mut g = Vec::new();
            axes(t, "", &mut g)?;
            grids.push(g);
        }
    } else {
        if !tables.is_empty() {
            eprintln!("note: --vary replaces the spec's {} [[sweep]] table(s)", tables.len());
        }
        grids.push(o.vary.iter().map(|v| parse_pair(v, true)).collect::<Result<Vec<_>>>()?);
    }
    let sets: Vec<(String, Value)> = o
        .set
        .iter()
        .map(|s| parse_pair(s, false).map(|(k, mut v)| (k, v.remove(0))))
        .collect::<Result<_>>()?;
    let seeds: Option<Vec<Value>> = match &o.seeds {
        Some(s) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Array(a)) => Some(a),
            _ => bail!("--seeds: a JSON list, e.g. '[1, 2, 3]'"),
        },
        None => None,
    };
    if grids.is_empty() && seeds.is_none() && sets.is_empty() {
        bail!(
            "{} declares no sweep: add a [[sweep]] table (world.params.KNOB = [a, b]) or pass --vary KEY='[a, b]'",
            path.display()
        );
    }
    let spec_dir = check::base_of(&path);
    let mut arms = expand(&base, &grids, &sets, seeds.as_deref())?;
    let bad = validate(&mut arms, &spec_dir, o.profile);
    let checked_ms = t0.elapsed().as_millis();
    if !bad.is_empty() {
        let mut s = format!(
            "openswarm sweep: {} is refused: {} of {} arms are invalid; nothing was written, leased or run\n\n",
            path.display(),
            bad.len(),
            arms.len()
        );
        for (id, label, why) in bad.iter().take(12) {
            let n: usize =
                id.trim_start_matches('v').split('s').next().unwrap_or("0").parse().unwrap_or(0);
            s.push_str(&format!(
                "  sweep arm {n} ({label}) is invalid: {}\n",
                why.lines().next().unwrap_or("")
            ));
        }
        if bad.len() > 12 {
            s.push_str(&format!("  ... and {} more\n", bad.len() - 12));
        }
        s.push_str(&format!(
            "\nfix: change the values in the [[sweep]] table (or --vary) so every arm is valid; every knob with its range: openswarm params {}\n",
            path.display()
        ));
        eprint!("{s}");
        return Ok(1);
    }
    // with --out, stdout carries only the arm spec paths
    let say = |line: String| if o.out.is_some() { eprintln!("{line}") } else { println!("{line}") };
    say(format!(
        "sweep: {}, {} arms; {}",
        path.display(),
        arms.len(),
        seeds_line(&arms, seeds.is_some())
    ));
    for a in arms.iter().take(50) {
        say(format!("  {:<6} {}", a.id, a.label()));
    }
    if arms.len() > 50 {
        say(format!("  ... {} more", arms.len() - 50));
    }
    say(format!(
        "all {} arms valid (types, ranges, world.teams against agents.count, bundle limits) in {checked_ms} ms",
        arms.len()
    ));
    if o.plan {
        return Ok(0);
    }
    let base_name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for a in &mut arms {
        rebase(&mut a.doc, &spec_dir);
    }
    if let Some(out) = &o.out {
        // the arm specs only (src/worlds/sweep.py's job): OUT must not exist
        if out.exists() {
            bail!("{} exists: --out takes a new directory", out.display());
        }
        let stem = path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let texts: Vec<(PathBuf, String)> = arms
            .iter()
            .map(|a| {
                Ok((out.join(format!("{stem}-{}.toml", a.id)), arm_text(a, &header, &base_name)?))
            })
            .collect::<Result<_>>()?;
        std::fs::create_dir_all(out)?;
        for (p, t) in texts {
            std::fs::write(&p, t)?;
            println!("{}", p.display());
        }
        return Ok(0);
    }
    let name = base["name"].as_str().unwrap_or("sweep").to_string();
    let dir = crate::cas::fresh_dir(&o.runs.join("sweeps"), &name);
    std::fs::create_dir_all(&dir)?;
    let dir = dir.canonicalize()?;
    let spec_bytes = raw.as_bytes();
    let _ = crate::cas::put(spec_bytes);
    let mut rows: Vec<Value> = Vec::new();
    for a in &arms {
        let adir = dir.join(&a.id);
        std::fs::create_dir(&adir)?;
        let spec = adir.join(check::PROJECT);
        std::fs::write(&spec, arm_text(a, &header, &base_name)?)?;
        if let Some(lock) = arm_lock(&path, &dir.display().to_string(), a) {
            let mut t = serde_json::to_string_pretty(&lock)?;
            t.push('\n');
            std::fs::write(adir.join(crate::project::LOCK), t)?;
        }
        let settings: Map<String, Value> =
            a.settings.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        rows.push(json!({"arm": a.id, "settings": settings, "seed": a.seed,
            "spec": spec.strip_prefix(&dir).unwrap_or(&spec), "status": "planned"}));
    }
    let mut doc = json!({"schema": "openswarm.sweep/1", "spec": path.display().to_string(),
        "spec_sha256": crate::cas::digest(spec_bytes),
        "mode": if o.play { "play" } else { "run" },
        "seeds": seeds_line(&arms, seeds.is_some()), "arms": rows});
    let save = |doc: &Value| -> Result<()> {
        let mut t = serde_json::to_string_pretty(doc)?;
        t.push('\n');
        std::fs::write(dir.join("sweep.json"), t)?;
        Ok(())
    };
    save(&doc)?;
    println!("sweep directory: {}", dir.display());
    // sweep --on: the project (absolute: each arm's host workflow runs from the arm's directory) is
    // every arm's home, and a Ctrl-C ends the sweep after the arm it reached tears down
    let home = std::fs::canonicalize(check::base_of(&path))?;
    let mut interrupts = o.on.as_ref().map(|_| Interrupts::new()).transpose()?;
    let mut failed = 0;
    for (i, a) in arms.iter().enumerate() {
        let spec = dir.join(&a.id).join(check::PROJECT);
        let ta = Instant::now();
        println!("arm {} of {} ({}): {}", i + 1, arms.len(), a.id, a.label());
        let (code, record) = if o.play {
            let record = dir.join(&a.id).join("play");
            let opts = crate::play::Opts {
                target: Some(spec.display().to_string()),
                step_ms: 100,
                host_dev: o.host_dev,
                record: Some(record.clone()),
                ..Default::default()
            };
            let code = crate::play::run(&opts).unwrap_or_else(|e| {
                eprintln!("arm {}: {e:#}", a.id);
                2
            });
            (code, record.exists().then_some(record))
        } else if let Some(target) = &o.on {
            run_on(target, o.ttl.as_deref(), &home, &dir.join(&a.id), i)?
        } else {
            std::fs::create_dir_all(&o.runs)?;
            let before = list_dir(&o.runs);
            let opts = crate::run::Opts {
                rid: None,
                spec: spec.clone(),
                runs: o.runs.clone(),
                image: None,
                ready_timeout: Duration::from_secs(180),
                endgame_timeout: Duration::from_secs(60),
                deployment: None,
                evidence: PathBuf::from(".runs/rust-migration/native"),
                no_archive: false,
            };
            let code = tokio::runtime::Runtime::new()?
                .block_on(crate::run::run(opts))
                .unwrap_or_else(|e| {
                    eprintln!("arm {}: {e:#}", a.id);
                    2
                });
            let new: Vec<PathBuf> = list_dir(&o.runs)
                .difference(&before)
                .filter(|p| p.is_dir() && p.file_name().is_some_and(|n| n != "sweeps"))
                .cloned()
                .collect();
            (code, new.into_iter().next())
        };
        if code != 0 {
            failed += 1;
        }
        let row = &mut doc["arms"][i];
        row["status"] = json!(if code == 0 { "ok" } else { "failed" });
        row["exit"] = json!(code);
        row["ms"] = json!(ta.elapsed().as_millis() as u64);
        row["record"] = record.map_or(Value::Null, |r| json!(r.display().to_string()));
        save(&doc)?;
        if let Some(int) = interrupts.as_mut() &&
            (code == 130 || int.fired())
        {
            for row in doc["arms"].as_array_mut().into_iter().flatten().skip(i + 1) {
                row["status"] = json!("skipped");
                row["why"] = json!("the sweep was interrupted");
            }
            save(&doc)?;
            println!(
                "sweep: interrupted at arm {} of {}; the rest are marked skipped in {}; the host stays up \
                 (`openswarm down --on {}` tears it down)",
                i + 1,
                arms.len(),
                dir.join("sweep.json").display(),
                o.on.as_deref().unwrap_or("TARGET")
            );
            return Ok(130);
        }
    }
    println!(
        "sweep: {} of {} arms ok in {:.1} s; every arm, failed or not, is in {}",
        arms.len() - failed,
        arms.len(),
        t0.elapsed().as_secs_f64(),
        dir.join("sweep.json").display()
    );
    if let Some(target) = &o.on {
        println!(
            "the {target} host stays up for the next run or sweep: `openswarm down --on {target}` tears it down"
        );
    }
    println!("next: openswarm compare {}", dir.display());
    Ok(if failed == 0 { 0 } else { 1 })
}

/// One arm through the host workflow's `run --on` (the same path as `openswarm run --on`), from
/// the arm's directory, with the base project as its home: every arm uses the project's lease, kit
/// pin and state, so the host and its kit are reused from one arm to the next. A host that cannot
/// take another registration (fixed account ids until deregistration, PRODUCT_ROADMAP S1b) is
/// released, and the arm runs once more on a fresh host: one host per arm from then on, and said.
fn run_on(
    target: &str,
    ttl: Option<&str>,
    home: &Path,
    arm: &Path,
    index: usize,
) -> Result<(i32, Option<PathBuf>)> {
    let attempt = |n: u32| -> Result<(i32, Value)> {
        let result = arm.join(format!("run-on-{n}.json"));
        let args = arm_args(target, ttl, home, arm, &result)?;
        let code =
            wait_ignoring_interrupts(crate::host::command("deploy-run", args)?.current_dir(arm))?;
        let outcome = openswarm_record::read_json(&result).unwrap_or(Value::Null);
        Ok((code, outcome))
    };
    let (mut code, mut outcome) = attempt(1)?;
    if code != 0 && index > 0 && outcome["refusal"] == "registration-failed" {
        println!(
            "the host did not take another registration (fixed account ids; same-host deregistration is \
             PRODUCT_ROADMAP S1b): releasing it and running this arm on a fresh host (one host per arm)"
        );
        let down = vec!["--on".into(), target.into(), "--project".into(), home.into()];
        wait_ignoring_interrupts(crate::host::command("down", down)?.current_dir(home))?;
        (code, outcome) = attempt(2)?;
    }
    Ok((code, outcome["record"].as_str().map(PathBuf::from)))
}

/// The host workflow's `deploy-run` arguments for one arm. `home` must be absolute: the workflow
/// runs from the arm's directory, where a relative home would name the arm itself.
fn arm_args(
    target: &str,
    ttl: Option<&str>,
    home: &Path,
    arm: &Path,
    result: &Path,
) -> Result<Vec<std::ffi::OsString>> {
    if !home.is_absolute() {
        bail!("sweep --on: the project directory {} must be absolute", home.display());
    }
    let mut args: Vec<std::ffi::OsString> = vec![
        arm.join(check::PROJECT).into(),
        "--on".into(),
        target.into(),
        "--home".into(),
        home.into(),
        "--result".into(),
        result.into(),
    ];
    if let Some(ttl) = ttl {
        args.extend(["--ttl".into(), ttl.into()]);
    }
    Ok(args)
}

/// Ctrl-C during `sweep --on`: registered once, before the first arm, it replaces the default
/// action (exit) for this process, so the arm's host workflow (same process group, its own
/// handler after `exec`) tears its run down while the sweep waits; the sweep then stops.
struct Interrupts {
    rt: tokio::runtime::Runtime,
    signal: tokio::signal::unix::Signal,
}

impl Interrupts {
    fn new() -> Result<Interrupts> {
        use tokio::signal::unix::{signal, SignalKind};
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        let signal = rt.block_on(async { signal(SignalKind::interrupt()) })?;
        Ok(Interrupts { rt, signal })
    }

    /// Whether a Ctrl-C arrived since the last look (never blocks).
    fn fired(&mut self) -> bool {
        let signal = &mut self.signal;
        self.rt.block_on(async {
            tokio::time::timeout(Duration::ZERO, signal.recv()).await.is_ok_and(|s| s.is_some())
        })
    }
}

/// Run `cmd` to completion; a Ctrl-C reaches the child (same process group), which tears its run
/// down, and [`Interrupts`] keeps this process alive to record it.
fn wait_ignoring_interrupts(cmd: &mut std::process::Command) -> Result<i32> {
    let mut child = cmd.spawn().context("starting the host workflow (python3)")?;
    let status = child.wait()?;
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return Ok(128 + sig);
        }
    }
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = "# a header\nname = \"x\"\n\n[world]\nname = \"market\"\nseed = 7\n\n[[sweep]]\nworld.params.k = [1, 2]\nagents.count = [3, 4]\n\n[[sweep]]\nagents.count = [9]\n\n[agents]\ncount = 2\n";

    #[test]
    fn sweep_tables_are_stripped_and_expand_to_the_union_of_their_grids() {
        let (text, tables) = strip(SPEC);
        assert_eq!(tables.len(), 2);
        assert!(text.starts_with("# a header") && !text.contains("sweep"), "{text}");
        let base = json!(text.parse::<toml::Table>().unwrap());
        let grids: Vec<_> = tables
            .iter()
            .map(|t| {
                let mut g = vec![];
                axes(t, "", &mut g).unwrap();
                g
            })
            .collect();
        let arms = expand(&base, &grids, &[], None).unwrap();
        assert_eq!(arms.len(), 5);
        // matched seeds: every arm keeps the base's
        assert!(arms.iter().all(|a| a.doc["world"]["seed"] == 7));
        assert_eq!(arms[4].doc["agents"]["count"], 9);
        assert_eq!(arms[0].doc["name"], "x-v1");
        let seeded = expand(&base, &grids, &[], Some(&[json!(1), json!(2)])).unwrap();
        assert_eq!(seeded.len(), 10);
        assert_eq!((seeded[0].id.as_str(), &seeded[1].doc["world"]["seed"]), ("v1s1", &json!(2)));
        let varied = vec![vec![("world.seed".to_string(), vec![json!(1)])]];
        assert!(expand(&base, &varied, &[], Some(&[json!(1)])).is_err());
    }

    #[test]
    fn every_invalid_arm_is_named_before_anything_runs() {
        let base = json!({"name": "s", "world": {"name": "market", "duration_s": 30.0, "teams": "2x2"},
            "agents": {"count": 4, "client": "scripted"},
            "sandbox": {"kind": "process", "reason": "test"}});
        let grid = vec![vec![("agents.count".to_string(), vec![json!(4), json!(5), json!(6)])]];
        let mut arms = expand(&base, &grid, &[], None).unwrap();
        let bad = validate(&mut arms, Path::new("."), None);
        let ids: Vec<&str> = bad.iter().map(|b| b.0.as_str()).collect();
        assert_eq!(ids, ["v2", "v3"], "{bad:?}");
        assert!(bad[0].2.contains("teams"), "{bad:?}");
    }

    #[test]
    fn an_arm_gets_its_project_as_an_absolute_home() {
        let r = Path::new("/r.json");
        let args =
            arm_args("do", None, Path::new("/p"), Path::new("/p/runs/sweeps/s/v1"), r).unwrap();
        let home = args.iter().position(|a| a == "--home").unwrap();
        assert_eq!(args[home + 1], "/p");
        assert_eq!(args[0], "/p/runs/sweeps/s/v1/openswarm.toml");
        // the workflow runs from the arm's directory, where "." would be the arm itself
        assert!(arm_args("do", None, Path::new("."), Path::new("/p/a"), r).is_err());
    }
}
