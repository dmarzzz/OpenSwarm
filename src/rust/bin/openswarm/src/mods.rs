//! Code mods (WORLD_UX slice 7): `openswarm new NAME --from WORLD --code` writes `world/world.py`
//! with `class Name(Base)` and the hooks to override, and `world/manifest.json`, a mod manifest:
//!
//! ```json
//! {"api": 2, "name": "road-trust", "entry": "world:RoadTrust", "base": {"catalog": "mapnet"},
//!  "params": {}, "constraints": []}
//! ```
//!
//! Its `params` and `constraints` extend the base's: the effective declaration (what `params`,
//! `check`, the resolver and the SDK read) is the base's knobs plus the mod's, and a mod cannot
//! redeclare a base knob. Packing flattens: the base world's sources and the mod's sources become
//! one bundle document (one digest, within the bundle limits) whose manifest is the effective
//! declaration without `base`, so the Witness and both world guests bind one digest and nothing
//! loads the base as a library. The base's digest is lineage the host computes at pack time
//! from the catalog's bytes (`openswarm.lock`'s `base`), never a claim the mod makes.

use std::path::Path;

use anyhow::{bail, Context as _, Result};
use serde_json::{json, Map, Value};

use crate::{catalog::Catalog, knobs};

/// The catalog world a mod manifest names as its base, if it is a mod.
pub fn base_key(manifest: &Value) -> Option<&str> {
    manifest.get("base")?.get("catalog")?.as_str()
}

/// The base world of a mod: its catalog key, bundle directory and typed manifest.
pub struct Base {
    pub dir: std::path::PathBuf,
    pub manifest: Value,
}

/// Resolve a mod's base in the catalog.
pub fn base(c: &Catalog, key: &str) -> Result<Base> {
    let w = c.worlds.get(key).with_context(|| {
        format!(
            "the mod's base {key:?} is not a catalog world ({})",
            c.worlds.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })?;
    let dir = c.root.join(&w.dir);
    let manifest = crate::resolved::read_manifest(&dir.join("manifest.json"))?;
    Ok(Base { dir, manifest })
}

/// The effective declaration of a mod: the base's knobs and constraints, then the mod's;
/// `name` and `entry` are the mod's; `base` is dropped (lineage lives in the lock).
pub fn merge(base: &Value, m: &Value) -> Result<Value> {
    let mut params: Map<String, Value> =
        base.get("params").and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(own) = m.get("params") {
        let own = own.as_object().context("the mod manifest's params is an object")?;
        for (k, v) in own {
            if params.contains_key(k) {
                bail!(
                    "the mod manifest redeclares the base's knob {k:?}: a mod adds knobs; change a base \
                     knob's value in openswarm.toml (world.params.{k})"
                );
            }
            params.insert(k.clone(), v.clone());
        }
    }
    let mut constraints: Vec<Value> =
        base.get("constraints").and_then(Value::as_array).cloned().unwrap_or_default();
    if let Some(own) = m.get("constraints") {
        constraints.extend(own.as_array().context("constraints is a list")?.iter().cloned());
    }
    let mut out = json!({
        "api": 2,
        "name": m.get("name").cloned().unwrap_or(Value::Null),
        "entry": m.get("entry").cloned().unwrap_or(Value::Null),
        "params": params,
    });
    if !constraints.is_empty() {
        out["constraints"] = Value::Array(constraints);
    }
    for k in m.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
        if !["api", "name", "entry", "params", "constraints", "base"].contains(&k.as_str()) {
            bail!("the mod manifest has {k:?}: a mod manifest is api, name, entry, base, params and constraints");
        }
    }
    openswarm_bundle::validate_manifest(&out)
        .map_err(|e| anyhow::anyhow!("the mod's effective manifest (base + mod): {e}"))?;
    Ok(out)
}

/// The declaration the host validates against for the manifest at `path`: the manifest itself, or
/// a mod's effective declaration (its base resolved in this checkout's catalog).
pub fn effective_manifest(path: &Path) -> Result<Value> {
    let m = crate::resolved::read_manifest(path)?;
    let Some(key) = base_key(&m) else { return Ok(m) };
    let c = knobs::catalog()?
        .context("a mod needs this checkout's catalog (src/worlds/catalog.toml)")?;
    let b = base(&c, key)?;
    merge(&b.manifest, &m)
}

/// Flatten a mod directory into one bundle document: the base's `.py` sources, then the mod's
/// (a name in both is refused), under the effective manifest. Returns the canonical bytes, the
/// skipped non-source names, and the base lineage (`catalog`, `bundle_sha256` of the base as
/// world-pack makes it from this checkout's bytes).
pub fn flatten(dir: &Path, m: &Value) -> Result<(Vec<u8>, Vec<String>, Value)> {
    let key = base_key(m).context("not a mod manifest")?;
    let c = knobs::catalog()?
        .context("a mod needs this checkout's catalog (src/worlds/catalog.toml)")?;
    let b = base(&c, key)?;
    let (base_raw, _) = crate::project::pack_dir(&b.dir)?;
    let base_doc: Value = serde_json::from_slice(&base_raw)?;
    let base_digest = crate::cas::digest(&base_raw);
    let (mut files, skipped) = crate::project::sources(dir)?;
    for (name, text) in base_doc["files"].as_object().context("base files")? {
        if files.contains_key(name) {
            bail!(
                "{name} is in both the mod ({}) and its base {key}: rename the mod's file",
                dir.display()
            );
        }
        files.insert(name.clone(), text.clone());
    }
    let manifest = merge(&b.manifest, m)?;
    let doc = json!({"schema": openswarm_bundle::SCHEMA, "manifest": manifest, "files": files});
    let raw = openswarm_proto::canonical(&doc).into_bytes();
    openswarm_bundle::parse(&raw).map_err(|e| {
        anyhow::anyhow!(
            "the flattened bundle (base {key} + mod, {} bytes, {} files) is refused: {e}; a bundle is at most {} files of {} bytes, {} bytes in all",
            raw.len(),
            files.len(),
            openswarm_bundle::MAX_FILES,
            openswarm_bundle::MAX_FILE,
            openswarm_bundle::MAX_BUNDLE
        )
    })?;
    let _ = crate::cas::put(&base_raw);
    Ok((raw, skipped, json!({"catalog": key, "bundle_sha256": base_digest})))
}

/// `road-trust` to `RoadTrust` (a Python class name).
pub fn class_name(name: &str) -> String {
    let s: String = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .map(|p| {
            let mut c = p.chars();
            c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
        })
        .collect();
    if s.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
        s
    } else {
        format!("W{s}")
    }
}

/// A project name as a bundle manifest name (`[a-z][a-z0-9-]{2,39}`).
pub fn manifest_name(name: &str) -> String {
    let mut n = name.to_string();
    if !n.starts_with(|c: char| c.is_ascii_lowercase()) {
        n = format!("w-{n}");
    }
    while n.len() < 3 {
        n.push('-');
        n.push('w');
    }
    n.truncate(40);
    n.trim_end_matches('-').to_string()
}

/// Write a mod of catalog world `key` into `dir/world/`: `world.py` (`class Name(Base)` with
/// the hooks to override, each calling the base) and the mod manifest. Returns the spec's
/// `world.name` (`world/world.py:Name`).
pub fn scaffold(dir: &Path, name: &str, c: &Catalog, key: &str) -> Result<String> {
    let w = c.worlds.get(key).with_context(|| {
        format!(
            "--code takes a catalog world as its base ({}); {key:?} is not one",
            c.worlds.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })?;
    let (module, base_class) = w.entry.split_once(':').context("catalog entry")?;
    let cls = class_name(name);
    if cls == base_class {
        bail!("the mod's class would be {cls}, the base's own name: choose another project name");
    }
    let mname = manifest_name(name);
    let py = format!(
        r#""""{name}: the catalog world {key} with your rules on top (openswarm new {name} --from {key} --code).

`openswarm build` flattens the base's sources ({module}.py) and this file into one bundle: one digest, the one a world
guest verifies, with the base's digest recorded as lineage in openswarm.lock. Override a hook and call the base for
everything you keep. The rules of any world hold here too: no clock, file, network or hash() order (iterate sorted);
`openswarm play` runs this game twice under different hash seeds (in a Docker container) and diffs every event.

A new knob goes in two places with the same default: `defaults` below and `params` in manifest.json (type, range,
doc). `openswarm params` lists it beside the base's knobs; set it in openswarm.toml as world.params.<name>.
"""
from {module} import {base_class}


class {cls}({base_class}):
    name = {mname:?}
    defaults = {{**{base_class}.defaults}}  # add your knobs here and in manifest.json

    def setup(self):
        super().setup()

    def act(self, t, agent, action, body):
        return super().act(t, agent, action, body)

    def view(self, agent, t):
        return super().view(agent, t)

    def scores(self):
        return super().scores()

    def rules(self):
        return super().rules()
"#
    );
    let manifest = json!({
        "api": 2,
        "name": mname,
        "entry": format!("world:{cls}"),
        "base": {"catalog": key},
        "params": {},
        "constraints": [],
    });
    let wdir = dir.join("world");
    std::fs::create_dir_all(&wdir)?;
    std::fs::write(wdir.join("world.py"), py)?;
    let mut text = serde_json::to_string_pretty(&manifest)?;
    text.push('\n');
    std::fs::write(wdir.join("manifest.json"), text)?;
    Ok(format!("world/world.py:{cls}"))
}

/// `openswarm build [SPEC] [--out FILE]`: pack the spec's world (a mod flattened with its base)
/// into the canonical bundle document, the payload a world drive carries, and keep it in the
/// content store. Prints one JSON line with the digest, size, file count, base lineage and time.
pub fn build(spec: Option<std::path::PathBuf>, out: Option<std::path::PathBuf>) -> Result<i32> {
    let t0 = std::time::Instant::now();
    let path = crate::check::spec_path(spec)?;
    let text = crate::resolved::read_spec(&path)?;
    let s = openswarm_proto::spec::SwarmSpec::from_toml(&text).map_err(|e| {
        anyhow::anyhow!("{}: {e}\nfix: openswarm check {}", path.display(), path.display())
    })?;
    let catalog = knobs::catalog()?;
    let w = knobs::resolve(&s.world.name, &crate::check::base_of(&path), catalog.as_ref())?;
    let Some(dir) = w.dir() else {
        bail!(
            "{} is a built-in world: there is nothing to build (its source is the SDK's)",
            s.world.name
        );
    };
    let p = crate::project::pack(dir)?;
    let digest = crate::cas::digest(&p.raw);
    let files = serde_json::from_slice::<Value>(&p.raw)?["files"].as_object().map_or(0, Map::len);
    let out = out.unwrap_or_else(|| crate::check::base_of(&path).join("build").join("bundle.json"));
    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out, &p.raw)?;
    let mut line = json!({"ok": true, "bundle_sha256": digest, "bytes": p.raw.len(), "files": files,
        "out": out.display().to_string(), "ms": t0.elapsed().as_secs_f64() * 1000.0});
    if let Some(b) = &p.base {
        line["base"] = b.clone();
        line["note"] = json!("one flattened bundle: the base's sources and the mod's, one digest");
    }
    println!("{line}");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_classes_and_manifest_names() {
        assert_eq!(class_name("road-trust"), "RoadTrust");
        assert_eq!(class_name("9lives"), "W9lives");
        assert_eq!(manifest_name("road-trust"), "road-trust");
        assert_eq!(manifest_name("x"), "x-w");
        assert_eq!(manifest_name("9"), "w-9");
    }

    #[test]
    fn a_mod_extends_and_cannot_redeclare_the_base() {
        let base = json!({"api": 2, "name": "mapnet", "entry": "task:MapNet",
            "params": {"a": {"type": "int", "default": 1, "min": 0, "max": 9}}});
        let m = json!({"api": 2, "name": "road-trust", "entry": "world:RoadTrust",
            "base": {"catalog": "mapnet"},
            "params": {"b": {"type": "int", "default": 2, "min": 0, "max": 9}}});
        let e = merge(&base, &m).unwrap();
        assert_eq!(e["entry"], "world:RoadTrust");
        assert!(
            e["params"]["a"].is_object() && e["params"]["b"].is_object() && e.get("base").is_none()
        );
        let bad = json!({"api": 2, "name": "road-trust", "entry": "world:RoadTrust",
            "base": {"catalog": "mapnet"},
            "params": {"a": {"type": "int", "default": 5, "min": 0, "max": 9}}});
        assert!(merge(&base, &bad)
            .unwrap_err()
            .to_string()
            .contains("redeclares the base's knob \"a\""));
    }
}
