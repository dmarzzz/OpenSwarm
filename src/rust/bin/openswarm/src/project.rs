//! Projects: `openswarm new NAME --from WORLD | --from-lab ID | --blank` and `openswarm init`.
//!
//! A project is a directory with `openswarm.toml` (the swarm spec `openswarm check` validates, not
//! a second format) and `openswarm.lock` (JSON the host computes: the world's bundle digest and
//! manifest level, the base world's digest, the SDK's source digest, and the lineage: which
//! catalog spec or lab experiment and arm the project started from). People edit the toml; the
//! tool writes the lock. A catalog world is named by its entry file in this checkout (so `check`
//! and `plan` find its typed `manifest.json` wherever the spec is), a knob change builds nothing,
//! and the lock pins the bundle digest the project was made against.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use serde_json::{json, Map, Value};

use crate::{
    catalog::{Catalog, Lab},
    check, knobs,
};

/// The lock file beside `openswarm.toml`.
pub const LOCK: &str = "openswarm.lock";
const LOCK_SCHEMA: &str = "openswarm.lock/1";

/// Where a project starts from.
#[derive(Debug, Clone)]
pub enum From {
    /// A catalog world or a built-in with a catalog family (`--from mapnet`).
    World(String),
    /// A lab experiment (`--from-lab mapnet-v4-m1-r1`), optionally one arm of it.
    Lab { id: String, arm: Option<String> },
    /// A commented skeleton world with a working stub game.
    Blank,
    /// A code mod of a catalog world (`--from mapnet --code`): `world/world.py` with
    /// `class Name(Base)` and its hooks, flattened with the base when packed (`mods`).
    Mod(String),
}

/// `[a-z0-9][a-z0-9-]{0,47}`: a project name (also the spec's run-name prefix).
fn project_name_ok(n: &str) -> bool {
    let b = n.as_bytes();
    (1..=48).contains(&b.len()) &&
        (b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) &&
        b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// A world directory's `.py` sources (name to text), every read bounded, and the names of other
/// entries (a spec beside its world, a cache) that world-pack would refuse until they move.
/// `manifest.json` is neither: [`pack`] reads it.
pub fn sources(dir: &Path) -> Result<(Map<String, Value>, Vec<String>)> {
    let mut skipped = Vec::new();
    let mut files = Map::new();
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .with_context(|| dir.display().to_string())?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for e in entries {
        let n = e.file_name().to_string_lossy().into_owned();
        if n == "manifest.json" {
            continue;
        }
        if !n.ends_with(".py") {
            if n != "__pycache__" {
                skipped.push(n);
            }
            continue;
        }
        let meta = std::fs::symlink_metadata(e.path())?;
        if !meta.is_file() || meta.len() > openswarm_bundle::MAX_FILE as u64 {
            bail!(
                "{n}: a world directory holds plain .py files and manifest.json of at most {} bytes",
                openswarm_bundle::MAX_FILE
            );
        }
        let text =
            std::fs::read_to_string(e.path()).with_context(|| e.path().display().to_string())?;
        files.insert(n, Value::String(text));
        if files.len() > openswarm_bundle::MAX_FILES {
            bail!("over {} source files", openswarm_bundle::MAX_FILES);
        }
    }
    Ok((files, skipped))
}

/// What packing a world directory made: the canonical bundle bytes, the skipped names, and for a
/// code mod (`mods`) the base's lineage (`catalog`, `bundle_sha256`).
pub struct Packed {
    pub raw: Vec<u8>,
    pub skipped: Vec<String>,
    pub base: Option<Value>,
}

/// world-pack in Rust: the canonical api 2 bundle document of a flat directory of `.py` sources
/// and its `manifest.json`, as the SDK's `openswarm.bundle.pack_directory` and
/// `openswarm world drive` encodes it; a mod's directory is flattened with its base (`mods`).
/// Nothing is imported; every read is bounded. The bytes are kept in the content store (`cas`)
/// so `repeat` can find them by digest. Other entries are skipped and named, as world-pack would
/// refuse the directory until they move.
pub fn pack(dir: &Path) -> Result<Packed> {
    let mpath = dir.join("manifest.json");
    let meta = std::fs::symlink_metadata(&mpath)
        .ok()
        .context("no manifest.json: a world bundle needs its api 2 typed manifest")?;
    if !meta.is_file() || meta.len() > openswarm_bundle::MAX_FILE as u64 {
        bail!(
            "manifest.json: a world directory holds plain .py files and manifest.json of at most {} bytes",
            openswarm_bundle::MAX_FILE
        );
    }
    let manifest = crate::resolved::read_manifest(&mpath)?;
    if crate::mods::base_key(&manifest).is_some() {
        let (raw, skipped, base) = crate::mods::flatten(dir, &manifest)?;
        let _ = crate::cas::put(&raw);
        return Ok(Packed { raw, skipped, base: Some(base) });
    }
    let (files, skipped) = sources(dir)?;
    let doc = json!({"schema": openswarm_bundle::SCHEMA, "manifest": manifest, "files": files});
    let raw = openswarm_proto::canonical(&doc).into_bytes();
    openswarm_bundle::parse(&raw)?;
    let _ = crate::cas::put(&raw);
    Ok(Packed { raw, skipped, base: None })
}

/// [`pack`]'s bytes and skipped names.
pub fn pack_dir(dir: &Path) -> Result<(Vec<u8>, Vec<String>)> {
    let p = pack(dir)?;
    Ok((p.raw, p.skipped))
}

/// `openswarm world drive SRC --out FILE` (`src/docs/WORLD_DRIVES.md`): the per-run world drive
/// of a world directory, or of the custom world a spec (a project's `openswarm.toml`) names. The
/// document is [`pack_dir`]'s canonical bytes; the drive is a pure function of them, so the same
/// sources give the same bytes on every host. No root, no external tool, nothing imported. `OUT`
/// is created new, mode 0444.
pub fn world_drive(src: &Path, out: &Path) -> Result<Value> {
    use std::{io::Write as _, os::unix::fs::OpenOptionsExt as _};
    let meta = std::fs::metadata(src).with_context(|| src.display().to_string())?;
    let (dir, class) = if meta.is_dir() {
        (src.to_path_buf(), None)
    } else {
        let spec = openswarm_proto::spec::SwarmSpec::from_toml(&crate::resolved::read_spec(src)?)
            .map_err(anyhow::Error::msg)?;
        let catalog = knobs::catalog().ok().flatten();
        let w = knobs::resolve(&spec.world.name, &check::base_of(src), catalog.as_ref())?;
        let dir = w.dir().with_context(|| {
            format!("{} names the built-in world {}: it takes no drive", src.display(), w.name)
        })?;
        (dir.to_path_buf(), w.class.clone())
    };
    let (doc, _) = pack_dir(&dir)?;
    let bundle = openswarm_bundle::parse(&doc)?;
    if let Some(class) = class {
        let entry_class = bundle.entry().split_once(':').map(|(_, c)| c);
        anyhow::ensure!(
            entry_class == Some(class.as_str()),
            "the spec's world class {class} is not the bundle's entry {}",
            bundle.entry()
        );
    }
    let drive = openswarm_bundle::drive::encode(&doc)?;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o444)
        .open(out)
        .with_context(|| out.display().to_string())?;
    f.write_all(&drive)?;
    f.sync_all()?;
    Ok(json!({
        "world_drive": out,
        "name": bundle.name(),
        "entry": bundle.entry(),
        "bundle_sha256": bundle.digest().as_str(),
        "drive_sha256": openswarm_bundle::drive::sha256(&drive),
        "bytes": drive.len(),
    }))
}

/// The lock beside a spec, if it reads as JSON.
pub fn read_lock(dir: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(dir.join(LOCK)).ok()?;
    serde_json::from_str(&text).ok().filter(|v: &Value| v["schema"] == LOCK_SCHEMA)
}

/// The lineage a record carries (`lineage.json`), from the `openswarm.lock` beside a spec: what
/// the project says it started from. A claim, labelled as one: `compare` decides lab-equivalent
/// or derived from the record's verified bytes, never from this.
pub fn lineage_of(spec: &Path) -> Option<Value> {
    let lock = read_lock(&check::base_of(spec))?;
    Some(json!({"schema": "openswarm.lineage/1",
        "note": "copied from openswarm.lock: a claim, not evidence (compare computes lab-equivalence from the record)",
        "lineage": lock["lineage"], "base": lock["base"], "world": lock["world"]}))
}

/// What the lock records about a world: kind, entry, knob count, bundle digest.
fn world_lock(w: &knobs::WorldKnobs) -> Result<(Value, Option<Value>)> {
    let kind = match w.kind {
        knobs::Kind::Builtin => "builtin",
        knobs::Kind::Catalog(_) => "catalog",
        knobs::Kind::File => "file",
    };
    let mut v = json!({"name": w.name, "kind": kind, "knobs": w.params().map_or(0, Map::len)});
    let mut base = None;
    if let Some(dir) = w.dir() {
        let packed = pack(dir)?;
        let (bytes, digest) = (packed.raw.len(), crate::cas::digest(&packed.raw));
        base = packed.base;
        let module = w.source.as_ref().and_then(|s| s.file_stem()).unwrap_or_default();
        v["entry"] = json!(format!(
            "{}:{}",
            module.to_string_lossy(),
            w.class.as_deref().unwrap_or_default()
        ));
        v["api"] = json!(2);
        v["bundle_sha256"] = json!(digest);
        v["bundle_bytes"] = json!(bytes);
        if base.is_some() {
            v["kind"] = json!("mod");
        }
    }
    Ok((v, base))
}

/// The SDK source digest the dev world host runs (`openswarm_record::digest::tree`).
fn sdk_lock() -> Value {
    let Some(repo) = knobs::checkout() else { return Value::Null };
    match openswarm_record::digest::tree(&repo.join("py/openswarm/src/openswarm"), ".py") {
        Ok((sha, files)) => json!({"source_sha256": sha, "files": files}),
        Err(_) => Value::Null,
    }
}

/// Write `openswarm.lock` for the spec in `dir` (checked first). `lineage` is kept from an
/// existing lock when `None`.
pub fn write_lock(dir: &Path, lineage: Option<Value>) -> Result<Value> {
    let spec = dir.join(check::PROJECT);
    let checked = match check::check(&spec, None, None)? {
        Ok(c) => c,
        Err(r) => bail!("{}", r.screen("init")),
    };
    let w = checked.world.context("the spec's world does not resolve in this checkout")?;
    let (mut world, mod_base) = world_lock(&w)?;
    // a project's unedited copy of a catalog world (`new --from-lab`, `--from`) is that catalog
    // world: same bytes, same pin; editing it makes it the project's own `file`
    let copy_of = (w.kind == knobs::Kind::File && mod_base.is_none())
        .then(|| {
            w.dir().and_then(|d| {
                crate::worldbox::catalog_copy_of(d, knobs::catalog().ok().flatten().as_ref())
            })
        })
        .flatten();
    if copy_of.is_some() {
        world["kind"] = json!("catalog");
    }
    let base = match (&w.kind, &copy_of) {
        (knobs::Kind::File, Some(key)) => {
            json!({"catalog": key, "bundle_sha256": world["bundle_sha256"]})
        }
        _ => match &w.kind {
            knobs::Kind::Catalog(key) => {
                json!({"catalog": key, "bundle_sha256": world["bundle_sha256"]})
            }
            knobs::Kind::Builtin => json!({"builtin": w.name}),
            // a code mod: the base digest the host computed from the catalog's bytes when it packed
            knobs::Kind::File => mod_base.unwrap_or(Value::Null),
        },
    };
    let lineage = lineage
        .or_else(|| read_lock(dir).map(|l| l["lineage"].clone()))
        .unwrap_or_else(|| json!({"from": "init"}));
    let previous = read_lock(dir);
    let mut lock = json!({
        "schema": LOCK_SCHEMA,
        "note": "written by openswarm (new, init); edit openswarm.toml, never this file",
        "world": world,
        "base": base,
        "sdk": sdk_lock(),
        "lineage": lineage,
        "openswarm": crate::VERSION,
    });
    // `run --on` pins the kit digest and the targets' first-seen host keys here; a re-lock keeps
    // them, except a kit pin this openswarm cannot use (`kit_pin_kept`)
    for kept in ["kit", "targets"] {
        if let Some(v) = previous.as_ref().and_then(|l| l.get(kept)).filter(|v| !v.is_null()) {
            if kept == "kit" && !kit_pin_kept(v, crate::support::KIT_SOURCE) {
                println!(
                    "kit pin {} dropped: built from other kit sources than this openswarm's; the next \
                     `run --on` resolves the kit (a prebuilt one on the host, else a build) and pins it",
                    v["digest"].as_str().map(|d| &d[..d.len().min(16)]).unwrap_or("?")
                );
                continue;
            }
            lock[kept] = v.clone();
        }
    }
    let mut text = serde_json::to_string_pretty(&lock)?;
    text.push('\n');
    std::fs::write(dir.join(LOCK), text)?;
    Ok(lock)
}

/// A lab experiment id, resolved through the catalog: the experiments group, or why not.
pub fn find_lab<'c>(c: &'c Catalog, id: &str) -> Result<&'c Lab> {
    if let Some(l) = c.lab.iter().find(|l| l.experiments.iter().any(|e| e == id)) {
        return Ok(l);
    }
    if let Some(u) = c.unavailable.iter().find(|u| {
        u.experiments.iter().any(|e| e == id) ||
            u.prefixes.iter().any(|p| id.starts_with(p.as_str()))
    }) {
        bail!(
            "lab experiment {id} ({} family, {}) cannot be rerun here: {} ({}).\n\
             Its owner, {}, holds the bundle; src/worlds/CATALOG.md \"Blocked families\" says what unblocks it.\n\
             fix: start from a world the catalog has: openswarm new NAME --from {}",
            u.family,
            u.owner,
            u.status,
            u.why,
            u.owner,
            c.worlds.keys().cloned().collect::<Vec<_>>().join(" | ")
        );
    }
    let mut near: Vec<&str> = c
        .lab
        .iter()
        .flat_map(|l| l.experiments.iter().map(String::as_str))
        .filter(|e| e.starts_with(id) || e.contains(id))
        .collect();
    if near.is_empty() {
        let all = c.lab.iter().flat_map(|l| l.experiments.iter().map(String::as_str));
        near.extend(knobs::nearest(id, all));
    }
    match near.as_slice() {
        [] => bail!(
            "lab experiment {id:?} is not in the catalog (src/worlds/catalog.toml lists every experiment it reruns).\n\
             fix: openswarm new NAME --from {}",
            c.worlds.keys().cloned().collect::<Vec<_>>().join(" | ")
        ),
        [one] if !one.starts_with(id) => bail!("lab experiment {id:?} is not in the catalog; did you mean {one}?\nfix: openswarm new NAME --from-lab {one}"),
        many => {
            let mut s = format!("lab experiment {id:?} matches {} catalog experiments; choose one:\n", many.len());
            for e in many.iter().take(20) {
                s.push_str(&format!("  openswarm new NAME --from-lab {e}\n"));
            }
            if many.len() > 20 {
                s.push_str(&format!("  ... and {} more (src/worlds/catalog.toml)\n", many.len() - 20));
            }
            bail!("{}", s.trim_end())
        }
    }
}

/// How a project's spec names a catalog world: its entry file in this checkout
/// (`/abs/src/worlds/mapnet/world/task.py:MapNet`), so `check`, `plan` and `play` find its typed
/// `manifest.json` from wherever the spec is; a built-in by its name.
/// A catalog world copied into the project's `world/` (its manifest and its flat `.py` files,
/// byte for byte, so the bundle's digest is the catalog's pin and `compare` still labels a run
/// lab-equivalent), named relatively: the project is whole on its own, on any machine, and the
/// world is there to read and edit (an edit changes the digest, and the label says derived).
/// A built-in has no files and keeps its name.
fn vendor_world(dir: &Path, c: &Catalog, key: &str) -> Result<String> {
    let Some(w) = c.worlds.get(key) else { return Ok(key.to_string()) };
    let (file, class) = c.entry_file(w);
    let src = file.parent().with_context(|| file.display().to_string())?;
    let dst = dir.join("world");
    std::fs::create_dir_all(&dst)?;
    for e in std::fs::read_dir(src)?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let meta = std::fs::symlink_metadata(e.path())?;
        if meta.is_file() && (name == "manifest.json" || name.ends_with(".py")) {
            std::fs::copy(e.path(), dst.join(&name))?;
        }
    }
    let base =
        file.file_name().with_context(|| file.display().to_string())?.to_string_lossy().to_string();
    Ok(format!("world/{base}:{class}"))
}

/// Rewrite a catalog spec into a project's `openswarm.toml`: the header replaced by the
/// lineage, the run name, `world.name` the catalog key, the seed when the experiment used
/// another, and the lab's model called for real (no money fields: spend is recorded, never
/// capped).
fn project_spec(
    source: &str,
    header: &[String],
    name: &str,
    world: &str,
    seed: Option<&str>,
) -> String {
    let mut out: String = header.iter().map(|l| format!("# {l}\n")).collect();
    let mut section = String::new();
    let mut started = false;
    for line in source.lines() {
        if !started && (line.starts_with('#') || line.trim().is_empty()) {
            continue; // the catalog spec's own header: the lineage above replaces it
        }
        started = true;
        let t = line.trim();
        if t.starts_with('[') {
            section = t.trim_matches(|c| c == '[' || c == ']').to_string();
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let key = t.split('=').next().unwrap_or_default().trim();
        let replaced = match (section.as_str(), key) {
            ("", "name") => Some(format!("name = {name:?}")),
            ("world", "name") => Some(format!("name = {world:?}")),
            ("world", "seed") => seed.map(|s| format!("seed = {s:?}")),
            ("gateway", "mode") if t.contains("\"mock\"") => {
                Some("mode = \"openai\"  # the lab's model, real calls; \"mock\" plays without a provider".into())
            }
            _ => None,
        };
        out.push_str(&replaced.unwrap_or_else(|| line.to_string()));
        out.push('\n');
        // the lab ran its agents one cold start at a time; the copy says explicitly that native
        // starts run eight at once (the kit helper's concurrent_starts)
        if section == "sandbox" &&
            key == "kind" &&
            t.contains("\"firecracker\"") &&
            !source.lines().any(|l| l.trim_start().starts_with("start_parallel"))
        {
            out.push_str("start_parallel = 8  # cold starts at once (the kit helper allows 8)\n");
        }
    }
    out
}

const BLANK_WORLD: &str = r#""""A new world: replace this game with yours.

Agents claim cells of a strip; a claimed cell scores one point for its owner. Every rule is here: the engine
calls these methods with the game time and keeps nothing else. A world is deterministic: no clock, no file, no
network, no `hash()` order (iterate sorted). `openswarm play` runs it twice under different hash seeds and diffs
every event, so an order that depends on Python's hashing fails there first.
"""
from openswarm.world import World


class Claims(World):
    name = 'claims'
    unit = 'cells'
    # the knobs' defaults; their types, ranges and meanings are in manifest.json beside this file
    # (`openswarm params` lists them; `openswarm check` and the SDK refuse a bad value)
    defaults = {'cells': 40, 'perClaim': 1}
    budget = {'actions': 60, 'perSecond': 1, 'burst': 3}

    def setup(self):
        self.owner = [None] * int(self.p['cells'])

    def act(self, t, agent, action, body):
        if action != 'claim':
            return False, 'the action is claim'
        cell = body.get('cell')
        if not isinstance(cell, int) or not 0 <= cell < len(self.owner):
            return False, 'cell is 0 to %d' % (len(self.owner) - 1)
        if self.owner[cell] is not None:
            return False, 'cell %d is taken' % cell
        self.owner[cell] = agent
        self.eng.post(agent, 'claim', '%s claimed cell %d' % (agent, cell), {'cell': cell})
        self.eng.score_events([agent])
        return True, {'cell': cell}

    def view(self, agent, t):
        return {'free': [i for i, o in enumerate(self.owner) if o is None][:50]}

    def scores(self):
        per = int(self.p['perClaim'])
        return {a: per * sum(1 for o in self.owner if o == a) for a in self.eng.agents}

    def rules(self):
        return 'Claim free cells of the strip; each cell you hold scores %d.' % int(self.p['perClaim'])

    def actions(self):
        return {'claim': '{"a":"claim","cell":N} takes a free cell'}

    def stub_move(self, agent, view, policy):
        free = view.get('free') or []  # the world's view keys sit beside the engine's
        return {'a': 'claim', 'cell': self.stub_rng(agent, view).pick(free)} if free else None
"#;

/// The blank world's typed declaration (manifest api 2): what `check`, `params` and the SDK read.
const BLANK_MANIFEST: &str = r#"{
  "api": 2,
  "name": "claims",
  "entry": "world:Claims",
  "params": {
    "cells": {"type": "int", "default": 40, "min": 1, "max": 1000, "doc": "cells on the strip"},
    "perClaim": {"type": "int", "default": 1, "min": 1, "max": 10, "doc": "points per claimed cell"}
  },
  "constraints": []
}
"#;

fn blank_spec(name: &str) -> String {
    format!(
        r#"# {name}: a new world (openswarm new --blank). The game is world/world.py; `openswarm play` runs it with
# scripted agents, `openswarm params` lists its knobs.
name = {name:?}

[world]
name = "world/world.py:Claims"
seed = 1
duration_s = 120
teams = "1x4"
params = {{cells = 40}}

[agents]
count = 4
client = "nanocodex"
model = "gpt-6-luna"

[sandbox]
kind = "firecracker"
cpus = 1
memory_mib = 1024
# cold starts at once on Firecracker (the kit helper allows 8);
# `run --on docker` starts its containers side by side whatever this says
start_parallel = 8

[gateway]
mode = "openai"
models = ["gpt-6-luna"]
"#
    )
}

/// What `new`/`init` made, for the summary line.
#[derive(Debug)]
pub struct Made {
    pub dir: PathBuf,
    pub lock: Value,
    pub notes: Vec<String>,
}

/// Write a project into `dir` (which must hold no `openswarm.toml`).
pub fn create(dir: &Path, name: &str, from: &From) -> Result<Made> {
    if !project_name_ok(name) {
        bail!("project name {name:?} is [a-z0-9][a-z0-9-]{{0,47}} (it prefixes every run id)");
    }
    if dir.join(check::PROJECT).exists() {
        bail!(
            "{} already holds {}: edit it, or `openswarm init` to re-lock it",
            dir.display(),
            check::PROJECT
        );
    }
    let mut notes = Vec::new();
    let (spec_text, lineage) = match from {
        From::Blank => {
            std::fs::create_dir_all(dir.join("world"))?;
            std::fs::write(dir.join("world/world.py"), BLANK_WORLD)?;
            std::fs::write(dir.join("world/manifest.json"), BLANK_MANIFEST)?;
            (blank_spec(name), json!({"from": "blank"}))
        }
        From::Mod(w) => {
            let c = knobs::catalog()?
                .context("no world catalog in this checkout (src/worlds/catalog.toml)")?;
            let start = c.worlds.get(w).map(|x| c.root.join(&x.start)).with_context(|| {
                format!(
                    "--code takes a catalog world as its base ({}); {w:?} is not one",
                    c.worlds.keys().cloned().collect::<Vec<_>>().join(", ")
                )
            })?;
            let rel = start.strip_prefix(&c.root).unwrap_or(&start).display().to_string();
            std::fs::create_dir_all(dir)?;
            let world = crate::mods::scaffold(dir, name, &c, w)?;
            let header = vec![
                format!("{name}: a code mod of the catalog world {w} ({rel}): world/world.py holds your rules,"),
                "every knob starts at the lab's value. Edit this file and world/; openswarm.lock is the tool's.".into(),
            ];
            let text = std::fs::read_to_string(&start)?;
            (
                project_spec(&text, &header, name, &world, None),
                json!({"from": "mod", "world": w, "catalog_spec": rel}),
            )
        }
        From::World(w) => {
            let c = knobs::catalog()?
                .context("no world catalog in this checkout (src/worlds/catalog.toml)")?;
            let Some(start) = c.start(w) else {
                let keys: Vec<&str> =
                    c.worlds.keys().chain(c.builtins.keys()).map(String::as_str).collect();
                let hint = knobs::nearest(w, keys.iter().copied())
                    .map(|n| format!("; did you mean {n}?"))
                    .unwrap_or_default();
                bail!("{w:?} is not a catalog world ({}){hint}", keys.join(", "));
            };
            let rel = start.strip_prefix(&c.root).unwrap_or(&start).display().to_string();
            let world = vendor_world(dir, &c, w)?;
            let header = vec![
                format!(
                    "{name}: from the catalog world {w} ({rel}): every knob at the lab's value."
                ),
                "Edit this file (openswarm params lists every knob); openswarm.lock is the tool's."
                    .into(),
            ];
            let text = std::fs::read_to_string(&start)?;
            (
                project_spec(&text, &header, name, &world, None),
                json!({"from": "catalog", "world": w, "catalog_spec": rel}),
            )
        }
        From::Lab { id, arm } => {
            let c = knobs::catalog()?
                .context("no world catalog in this checkout (src/worlds/catalog.toml)")?;
            let lab = find_lab(&c, id)?;
            if lab.arms.is_empty() {
                bail!("{id}: the catalog lists no arm for it");
            }
            let (arm_name, spec_rel) = match arm {
                Some(a) => lab.arms.iter().find(|(n, _)| n == a).cloned().with_context(|| {
                    format!(
                        "{id} has no arm {a:?}; its arms: {}",
                        lab.arms.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")
                    )
                })?,
                None => lab.arms[0].clone(),
            };
            if arm.is_none() && lab.arms.len() > 1 {
                notes.push(format!(
                    "{id} has {} arms ({}); this project is arm {arm_name}. Another: openswarm new NAME --from-lab {id} --arm ARM",
                    lab.arms.len(),
                    lab.arms.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", "),
                ));
            }
            let world = c
                .worlds
                .keys()
                .find(|k| c.worlds[*k].dir.starts_with(&format!("{}/", lab.family)))
                .map(|k| vendor_world(dir, &c, k))
                .transpose()?;
            let start = c.root.join(&spec_rel);
            let text = std::fs::read_to_string(&start)?;
            let world = match world {
                Some(w) => w,
                None => {
                    // a built-in family: the spec names its built-in world already
                    let spec = openswarm_proto::spec::SwarmSpec::from_toml(&text)
                        .map_err(anyhow::Error::msg)?;
                    spec.world.name
                }
            };
            let header = vec![
                format!("{name}: lab experiment {id}, arm {arm_name} ({} family; catalog spec {spec_rel}).", lab.family),
                "World, knobs, agents and model as the lab declared them. Edit this file (openswarm params lists".into(),
                "every knob); openswarm.lock is the tool's.".into(),
            ];
            let spec = project_spec(&text, &header, name, &world, lab.seed.as_deref());
            let lineage = json!({"from": "lab", "experiment": id, "arm": arm_name, "family": lab.family,
                                 "catalog_spec": spec_rel, "seed": lab.seed, "lab_bundle": lab.lab_bundle});
            (spec, lineage)
        }
    };
    std::fs::create_dir_all(dir)?;
    let spec_path = dir.join(check::PROJECT);
    std::fs::write(&spec_path, spec_text)?;
    match write_lock(dir, Some(lineage)) {
        Ok(lock) => Ok(Made { dir: dir.to_path_buf(), lock, notes }),
        Err(e) => {
            // never leave a half-made project behind
            let _ = std::fs::remove_file(&spec_path);
            Err(e)
        }
    }
}

/// `openswarm new NAME ...`: the project directory `./NAME`.
pub fn new(name: &str, from: &From) -> Result<i32> {
    let dir = PathBuf::from(name);
    if dir.exists() {
        bail!("{name} already exists: choose another name, or `cd {name} && openswarm init`");
    }
    let made = create(&dir, name, from);
    if made.is_err() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    summary(&made?);
    Ok(0)
}

/// Whether a re-lock keeps the lock's kit pin: only one from this binary's kit sources
/// (`kit.source`, the id `run --on` records). A pin from other sources (the binary moved on) or
/// without a source (an older lock) would make the first `run --on` refuse with `kit-mismatch`;
/// it is dropped so the planner resolves the kit. A binary built without git knows no kit source
/// and keeps the pin.
fn kit_pin_kept(pin: &Value, kit_source: &str) -> bool {
    kit_source.is_empty() || pin["source"].as_str() == Some(kit_source)
}

/// `openswarm init [--from ...]`: a project in this directory, or (with no flag and an existing
/// `openswarm.toml`) a fresh lock for it.
pub fn init(from: Option<&From>) -> Result<i32> {
    let here = std::env::current_dir()?;
    if from.is_none() && here.join(check::PROJECT).is_file() {
        let lock = write_lock(Path::new("."), None)?;
        summary(&Made { dir: PathBuf::from("."), lock, notes: vec![] });
        return Ok(0);
    }
    let name: String = here
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let name = name.trim_matches('-');
    let name = if name.is_empty() { "project" } else { name };
    summary(&create(Path::new("."), name, from.unwrap_or(&From::Blank))?);
    Ok(0)
}

fn summary(m: &Made) {
    let w = &m.lock["world"];
    let digest =
        w["bundle_sha256"].as_str().map(|d| format!(", bundle {}", &d[..12])).unwrap_or_default();
    println!(
        "{}: {} + {} (world {}, {} knobs, api {}{digest})",
        m.dir.display(),
        check::PROJECT,
        LOCK,
        w["name"].as_str().unwrap_or("?"),
        w["knobs"],
        w["api"]
    );
    for n in &m.notes {
        println!("note: {n}");
    }
    let cd =
        if m.dir == Path::new(".") { String::new() } else { format!("cd {} && ", m.dir.display()) };
    if w["kind"] == "mod" {
        let b = &m.lock["base"];
        println!(
            "mod: world/world.py extends {} (base bundle {}..., computed from the catalog's bytes); one flattened bundle",
            b["catalog"].as_str().unwrap_or("?"),
            b["bundle_sha256"].as_str().map_or("?", |d| &d[..12])
        );
        println!(
            "next: {cd}edit world/world.py, openswarm build, openswarm play (your code runs in a Docker container), openswarm run --on docker"
        );
        return;
    }
    println!(
        "next: {cd}openswarm params, edit {}, openswarm check, openswarm play",
        check::PROJECT
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("osw-project-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_lab_experiment_makes_a_checked_project_with_lineage() {
        let d = scratch("lab");
        let p = d.join("road-trust");
        let m = create(
            &p,
            "road-trust",
            &From::Lab { id: "mapnet-v4-m1-r1".into(), arm: Some("peers".into()) },
        )
        .unwrap();
        let spec = std::fs::read_to_string(p.join(check::PROJECT)).unwrap();
        // the catalog world is copied into the project and named relatively: the project is whole
        assert!(spec.contains("name = \"world/task.py:MapNet\""), "{spec}");
        assert!(p.join("world/task.py").is_file() && p.join("world/manifest.json").is_file());
        assert_eq!(m.lock["world"]["kind"], "catalog");
        assert_eq!(m.lock["base"]["catalog"], "mapnet");
        assert!(spec.contains("seed = \"map-1\""), "{spec}");
        assert!(spec.contains("mode = \"openai\"") && !spec.contains("usd"), "{spec}");
        assert_eq!(m.lock["lineage"]["arm"], "peers");
        assert_eq!(m.lock["world"]["api"], 2);
        assert_eq!(m.lock["base"]["bundle_sha256"], m.lock["world"]["bundle_sha256"]);
        // the default arm is the first declared, said aloud
        let m = create(&d.join("x"), "x", &From::Lab { id: "mapnet-v4-m2-r1".into(), arm: None })
            .unwrap();
        assert!(
            m.notes[0].contains("4 arms (ceo, hubs, peers, solo); this project is arm ceo"),
            "{:?}",
            m.notes
        );
        let s = std::fs::read_to_string(d.join("x").join(check::PROJECT)).unwrap();
        assert!(s.contains("seed = \"map-2\""), "{s}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn ambiguous_blocked_and_unknown_lab_ids_explain_themselves() {
        let c = knobs::catalog().unwrap().unwrap();
        let e = find_lab(&c, "mapnet-v4").unwrap_err().to_string();
        assert!(e.contains("choose one") && e.contains("--from-lab mapnet-v4-m1-r1"), "{e}");
        let e = find_lab(&c, "coal-v3-orch").unwrap_err().to_string();
        assert!(
            e.contains("blocked") && e.contains("collaborator") && e.contains("withheld"),
            "{e}"
        );
        let e = find_lab(&c, "mapnet-v2-m9").unwrap_err().to_string();
        assert!(e.contains("did you mean") || e.contains("choose one"), "{e}");
        assert!(find_lab(&c, "nothing-like-it-at-all")
            .unwrap_err()
            .to_string()
            .contains("not in the catalog"));
    }

    #[test]
    fn the_host_packs_the_catalog_worlds_as_the_sdk_does() {
        // the digests `openswarm.bundle.pack_directory` gives for the same directories: the lock's
        // bundle digest is the one a kit built from this checkout would register
        let c = knobs::catalog().unwrap().unwrap();
        for (key, digest) in [
            ("mapnet", "4b9dd576a5f4ab6a40ff907883e17ce4172dcdcf9aea7f8b5d914122e103ba6d"),
            ("allocator", "29c80001ec8d7de02fe617ba9f52d0a9d4a430f6327f38aeaa2f753057894f39"),
            ("spinup", "921138c3cfff835a523224837af717577ec1708710a58af7cf95f0f746840301"),
            ("pixels", "01eec03e46a3ede82bac7c2f8c93f813016d915d83ff3a4f5a1d8c80a76950da"),
        ] {
            let w = knobs::resolve(key, Path::new("/"), Some(&c)).unwrap();
            let (raw, _) = pack_dir(w.dir().unwrap()).unwrap();
            assert_eq!(crate::cas::digest(&raw), digest, "{key}");
        }
    }

    #[test]
    fn bundle_limits_refuse_and_strangers_are_named() {
        let d = scratch("limits");
        std::fs::write(d.join("manifest.json"), BLANK_MANIFEST.replace("world:Claims", "big:Big"))
            .unwrap();
        std::fs::write(d.join("spec.toml"), "name = \"x\"\n").unwrap();
        std::fs::write(d.join("big.py"), "class Big: pass\n").unwrap();
        let (_, skipped) = pack_dir(&d).unwrap();
        assert_eq!(skipped, ["spec.toml"]);
        std::fs::write(d.join("big.py"), "#".repeat(openswarm_bundle::MAX_FILE + 1)).unwrap();
        let e = pack_dir(&d).unwrap_err().to_string();
        assert!(e.contains("at most 65536 bytes"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_relock_keeps_only_a_kit_pin_from_this_binarys_kit_sources() {
        let ours = "a".repeat(64);
        let pin = |source: Option<&str>| json!({"digest": "d".repeat(64), "source": source});
        assert!(kit_pin_kept(&pin(Some(&ours)), &ours));
        assert!(!kit_pin_kept(&pin(Some(&"b".repeat(64))), &ours), "the binary moved on");
        assert!(!kit_pin_kept(&pin(None), &ours), "an older lock without a kit source");
        assert!(kit_pin_kept(&pin(Some(&"b".repeat(64))), ""), "a binary without git keeps it");
    }

    #[test]
    fn blank_and_catalog_projects_check_and_lock() {
        let d = scratch("blank");
        let m = create(&d.join("mine"), "mine", &From::Blank).unwrap();
        assert_eq!(
            (m.lock["world"]["kind"].as_str(), m.lock["world"]["api"].as_u64()),
            (Some("file"), Some(2))
        );
        let m = create(&d.join("rec"), "rec", &From::World("recall".into())).unwrap();
        assert_eq!(m.lock["world"]["kind"], "builtin");
        let e =
            create(&d.join("bad"), "bad", &From::World("mapnte".into())).unwrap_err().to_string();
        assert!(e.contains("did you mean mapnet?"), "{e}");
        assert!(create(&d.join("Bad"), "Bad", &From::Blank).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
