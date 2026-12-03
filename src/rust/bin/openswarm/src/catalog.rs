//! The world catalog, `src/worlds/catalog.toml`: the catalog worlds (`new --from mapnet`,
//! `params mapnet`), the built-in worlds with a family, the lab experiments each family reruns (arm
//! by arm, with their specs) and the lab experiments it cannot rerun and why. Read as data only;
//! nothing in the catalog is imported or run here.

use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

use anyhow::{bail, Context as _, Result};
use serde::Deserialize;

/// The schema this reader takes.
pub const SCHEMA: &str = "openswarm.catalog.v1";
/// The catalog file, in the catalog directory.
pub const FILE: &str = "catalog.toml";
/// The largest catalog file read.
const MAX_BYTES: u64 = 256 << 10;

/// A catalog world: a bundle directory of flat `.py` sources and its entry.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct World {
    /// The bundle directory, relative to the catalog directory.
    pub dir: String,
    /// `module:Class`.
    pub entry: String,
    /// The spec `new --from <key>` starts from, relative to the catalog directory.
    pub start: String,
    /// The pinned bundle digest (64 hex, as world-pack makes it from `dir`): `compare` calls a
    /// record lab-equivalent only when its bundle digest is this pin and its knobs are the lab
    /// declaration's. A test keeps the pin equal to the checkout's bytes.
    #[serde(default)]
    pub bundle: Option<String>,
}

/// A built-in world with a catalog family.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Builtin {
    /// The spec `new --from <key>` starts from.
    pub start: String,
}

/// Lab experiments that ran the same game, arm by arm.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lab {
    /// The catalog family (a directory of the catalog).
    pub family: String,
    /// The lab experiment ids.
    pub experiments: Vec<String>,
    /// The game seed these experiments used, when it is not the spec's.
    #[serde(default)]
    pub seed: Option<String>,
    /// The lab's task bundle digest (or its prefix), for lineage.
    #[serde(default)]
    pub lab_bundle: Option<String>,
    /// `[arm, spec]` in the lab declaration's order.
    pub arms: Vec<(String, String)>,
}

/// Lab experiments the catalog cannot rerun.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Unavailable {
    /// The lab family.
    pub family: String,
    /// Who ran it.
    pub owner: String,
    /// `blocked`, `not portable` or `not ported`.
    pub status: String,
    /// Exact ids.
    pub experiments: Vec<String>,
    /// Id prefixes that also match.
    pub prefixes: Vec<String>,
    /// Why, in one sentence.
    pub why: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Doc {
    schema: String,
    #[serde(default)]
    worlds: BTreeMap<String, World>,
    #[serde(default)]
    builtins: BTreeMap<String, Builtin>,
    #[serde(default)]
    lab: Vec<Lab>,
    #[serde(default)]
    unavailable: Vec<Unavailable>,
}

/// The parsed catalog and the directory it lives in.
#[derive(Debug, Clone)]
pub struct Catalog {
    /// The catalog directory (`src/worlds`).
    pub root: PathBuf,
    /// Catalog worlds by key.
    pub worlds: BTreeMap<String, World>,
    /// Built-in worlds with a family, by built-in name.
    pub builtins: BTreeMap<String, Builtin>,
    /// Rerunnable lab experiments.
    pub lab: Vec<Lab>,
    /// Lab experiments the catalog cannot rerun.
    pub unavailable: Vec<Unavailable>,
}

/// A relative path that stays inside the catalog directory (no root, no `..`).
fn inside(p: &str) -> bool {
    !p.is_empty() && Path::new(p).components().all(|c| matches!(c, Component::Normal(_)))
}

impl Catalog {
    /// The catalog directory of a checkout whose Rust workspace is `repo` (`src/rust`).
    pub fn dir(repo: &Path) -> PathBuf {
        repo.join("../worlds")
    }

    /// The catalog of the checkout at `repo`, or `None` when it has none.
    pub fn load(repo: &Path) -> Result<Option<Catalog>> {
        let root = Catalog::dir(repo);
        let path = root.join(FILE);
        let Ok(meta) = std::fs::metadata(&path) else { return Ok(None) };
        if !meta.is_file() || meta.len() > MAX_BYTES {
            bail!("{} is not a file of at most {MAX_BYTES} bytes", path.display());
        }
        let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
        let root = root.canonicalize().with_context(|| root.display().to_string())?;
        Catalog::parse(&text, root).map(Some)
    }

    /// Parse a catalog document whose relative paths are under `root`.
    pub fn parse(text: &str, root: PathBuf) -> Result<Catalog> {
        let doc: Doc = toml::from_str(text).map_err(|e| anyhow::anyhow!("{FILE}: {e}"))?;
        if doc.schema != SCHEMA {
            bail!("{FILE}: schema {:?} is not {SCHEMA}", doc.schema);
        }
        let paths = doc
            .worlds
            .values()
            .flat_map(|w| [w.dir.as_str(), w.start.as_str()])
            .chain(doc.builtins.values().map(|b| b.start.as_str()))
            .chain(doc.lab.iter().flat_map(|l| l.arms.iter().map(|(_, s)| s.as_str())));
        for p in paths {
            if !inside(p) {
                bail!("{FILE}: {p:?} is not a relative path inside the catalog");
            }
        }
        for (key, w) in &doc.worlds {
            if openswarm_record::world::BUILTIN.contains(&key.as_str()) ||
                key.contains([':', '/', '.'])
            {
                bail!("{FILE}: catalog world {key:?} shadows a built-in or a path");
            }
            if w.entry.split_once(':').is_none_or(|(m, c)| m.is_empty() || c.is_empty()) {
                bail!("{FILE}: {key}: entry is module:Class");
            }
        }
        Ok(Catalog {
            root,
            worlds: doc.worlds,
            builtins: doc.builtins,
            lab: doc.lab,
            unavailable: doc.unavailable,
        })
    }

    /// A catalog world's entry file and class: `<root>/<dir>/<module>.py`, `Class`.
    pub fn entry_file(&self, w: &World) -> (PathBuf, String) {
        let (module, class) = w.entry.split_once(':').unwrap_or_default();
        (self.root.join(&w.dir).join(format!("{module}.py")), class.to_string())
    }

    /// The spec a world key starts from (`new --from`), for a catalog world or a built-in.
    pub fn start(&self, key: &str) -> Option<PathBuf> {
        let rel = self
            .worlds
            .get(key)
            .map(|w| &w.start)
            .or_else(|| self.builtins.get(key).map(|b| &b.start))?;
        Some(self.root.join(rel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checkouts_catalog_reads_and_its_paths_exist() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        // every catalog world carries its typed manifest beside its source
        let c = Catalog::load(&repo).unwrap().expect("src/worlds/catalog.toml");
        for (key, w) in &c.worlds {
            let (file, class) = c.entry_file(w);
            assert!(file.is_file() && !class.is_empty(), "{key}: {}", file.display());
            assert!(file.with_file_name("manifest.json").is_file(), "{key}: manifest.json");
            assert!(c.start(key).unwrap().is_file(), "{key}: start");
            // the pin `compare` checks lab-equivalence against is this checkout's bundle
            let (raw, _) = crate::project::pack_dir(&c.root.join(&w.dir)).unwrap();
            assert_eq!(
                w.bundle.as_deref(),
                Some(crate::cas::digest(&raw).as_str()),
                "{key}: bundle pin"
            );
        }
        for l in &c.lab {
            for (arm, spec) in &l.arms {
                assert!(c.root.join(spec).is_file(), "{}: {arm}: {spec}", l.experiments[0]);
            }
        }
        let ids: Vec<&String> = c.lab.iter().flat_map(|l| &l.experiments).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), ids.len(), "an experiment id is listed twice");
    }

    #[test]
    fn paths_that_leave_the_catalog_and_shadowing_keys_are_refused() {
        let root = PathBuf::from("/c");
        let w = |dir: &str, key: &str| {
            format!(
                "schema = \"{SCHEMA}\"\n[worlds.{key}]\ndir = \"{dir}\"\nentry = \"t:T\"\nstart = \"s.toml\"\n"
            )
        };
        assert!(Catalog::parse(&w("x/world", "x"), root.clone()).is_ok());
        let e = Catalog::parse(&w("../x", "x"), root.clone()).unwrap_err().to_string();
        assert!(e.contains("inside the catalog"), "{e}");
        let e = Catalog::parse(&w("/etc", "x"), root.clone()).unwrap_err().to_string();
        assert!(e.contains("inside the catalog"), "{e}");
        let e = Catalog::parse(&w("x", "market"), root).unwrap_err().to_string();
        assert!(e.contains("shadows a built-in"), "{e}");
    }
}
