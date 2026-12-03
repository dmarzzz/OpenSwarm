//! A world's typed knobs as data, for `openswarm params` and the project verbs: a built-in's
//! declaration packaged with the SDK (`param_schemas.json`, the one `openswarm_proto::params`
//! compiles in) or a custom world's `manifest.json` beside its source (`resolved::read_manifest`).
//! Nothing here imports or runs a world.

use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

use anyhow::{bail, Context as _, Result};
use openswarm_record::world::BUILTIN;
use serde_json::{Map, Value};

use crate::catalog::Catalog;

/// The built-in declarations: the same bytes `openswarm_proto::params` validates against.
const BUILTIN_SCHEMAS: &str =
    include_str!("../../../py/openswarm/src/openswarm/param_schemas.json");

/// What kind of world a name resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A built-in SDK world (`market`).
    Builtin,
    /// A world of the checkout's catalog (`src/worlds/<family>/world`).
    Catalog(String),
    /// Any other `path/world.py:Class`.
    File,
}

/// A resolved world and its typed declaration.
#[derive(Debug, Clone)]
pub struct WorldKnobs {
    /// What was named.
    pub name: String,
    pub kind: Kind,
    /// The entry file of a catalog or file world (absolute).
    pub source: Option<PathBuf>,
    /// The class of a catalog or file world.
    pub class: Option<String>,
    /// The declaration: `params` (and `constraints`); `None` when a custom world has no
    /// `manifest.json` (untyped: new launches refuse it).
    pub schema: Option<Value>,
}

impl WorldKnobs {
    /// The declared knobs, in declaration order.
    pub fn params(&self) -> Option<&Map<String, Value>> {
        self.schema.as_ref()?.get("params")?.as_object()
    }

    /// The world's bundle directory (catalog and file worlds).
    pub fn dir(&self) -> Option<&Path> {
        self.source.as_deref().and_then(Path::parent)
    }

    /// For headers: `mapnet (catalog world task:MapNet, typed, 19 knobs)`.
    pub fn describe(&self) -> String {
        let typed = match self.params() {
            Some(p) => format!("typed, {} knobs", p.len()),
            None => "untyped: no manifest.json".into(),
        };
        let entry = match (&self.source, &self.class) {
            (Some(s), Some(c)) => {
                format!(" {}:{c}", s.file_stem().unwrap_or_default().to_string_lossy())
            }
            _ => String::new(),
        };
        match &self.kind {
            Kind::Builtin => format!("{} (built-in world, {typed})", self.name),
            Kind::Catalog(key) => format!("{key} (catalog world{entry}, {typed})"),
            Kind::File => format!("{} (world file, {typed})", self.name),
        }
    }
}

/// The source tree the catalog, the SDK and the host workflow come from (`src/rust` of it):
/// `OPENSWARM_DEV_ROOT` (a working checkout, for development), else the tree this binary carries
/// (`support::root`, written once under the user's cache). Never the directory the binary was
/// built in: an installed binary must behave the same wherever it was compiled.
pub fn checkout() -> Option<PathBuf> {
    crate::run::repo().or_else(|| match crate::support::root() {
        Ok(root) => Some(root.join("src/rust")),
        Err(e) => {
            eprintln!("warning: the files this binary carries could not be written: {e:#}");
            None
        }
    })
}

/// How `play` runs world programs: the dev checkout's SDK through uv, else the SDK this binary
/// carries with the system's Python (>= 3.11; `OPENSWARM_PYTHON` names another).
pub fn world_hosts() -> openswarm_record::world::Hosts {
    match crate::run::repo() {
        Some(repo) => openswarm_record::world::Hosts::new(Some(repo)),
        None => openswarm_record::world::Hosts::carried(crate::support::sdk().ok()),
    }
}

/// The catalog of [`checkout`], if any.
pub fn catalog() -> Result<Option<Catalog>> {
    match checkout() {
        Some(repo) => Catalog::load(&repo),
        None => Ok(None),
    }
}

/// A built-in's declaration.
pub fn builtin_schema(name: &str) -> Option<&'static Value> {
    static DATA: OnceLock<Value> = OnceLock::new();
    DATA.get_or_init(|| serde_json::from_str(BUILTIN_SCHEMAS).unwrap_or(Value::Null))["worlds"]
        .get(name)
}

/// Which catalog world, if any, has this entry file.
fn catalog_key(c: &Catalog, file: &Path) -> Option<String> {
    c.worlds.iter().find(|(_, w)| c.entry_file(w).0 == file).map(|(k, _)| k.clone())
}

/// Resolve a world as `params` and the project verbs name it: a built-in, a catalog key
/// (`mapnet`), or `path/world.py:Class` (relative to `base`).
pub fn resolve(name: &str, base: &Path, catalog: Option<&Catalog>) -> Result<WorldKnobs> {
    if BUILTIN.contains(&name) {
        return Ok(WorldKnobs {
            name: name.into(),
            kind: Kind::Builtin,
            source: None,
            class: None,
            schema: builtin_schema(name).cloned(),
        });
    }
    let (path, class) = if let Some((c, w)) =
        catalog.and_then(|c| c.worlds.get(name).map(|w| (c, w)))
    {
        c.entry_file(w)
    } else if let Some((file, class)) =
        name.rsplit_once(':').filter(|(f, c)| f.ends_with(".py") && !c.is_empty())
    {
        (base.join(file), class.to_string())
    } else {
        let known: Vec<&str> =
            catalog.map(|c| c.worlds.keys().map(String::as_str).collect()).unwrap_or_default();
        let all = BUILTIN.iter().copied().chain(known.iter().copied());
        let hint = nearest(name, all).map(|n| format!("; did you mean {n}?")).unwrap_or_default();
        bail!(
            "world {name:?} is not a built-in ({}), a catalog world ({}) or path/to/world.py:Class{hint}",
            BUILTIN.join(", "),
            if known.is_empty() { "none here".to_string() } else { known.join(", ") }
        );
    };
    let path = path.canonicalize().with_context(|| format!("world file {}", path.display()))?;
    let sidecar = path.with_file_name("manifest.json");
    let schema =
        if sidecar.exists() { Some(crate::mods::effective_manifest(&sidecar)?) } else { None };
    let kind = match catalog.and_then(|c| catalog_key(c, &path)) {
        Some(k) => Kind::Catalog(k),
        None => Kind::File,
    };
    Ok(WorldKnobs { name: name.into(), kind, source: Some(path), class: Some(class), schema })
}

/// Levenshtein distance (for the world-name hint; knob typos are the resolver's).
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut next = vec![i + 1];
        for (j, y) in b.iter().enumerate() {
            next.push((next[j] + 1).min(row[j + 1] + 1).min(row[j] + usize::from(x != *y)));
        }
        row = next;
    }
    row[b.len()]
}

/// The closest name, when it is close enough to be a typo.
pub fn nearest<'a>(name: &str, names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let best = names.into_iter().min_by_key(|n| (distance(name, n), *n))?;
    (distance(name, best) <= (name.chars().count() / 3).max(2)).then_some(best)
}

/// A knob's range or choices, for the table.
pub fn range_text(decl: &Value) -> String {
    let base = match decl["type"].as_str().unwrap_or_default() {
        "int" | "number" => format!("{}..{}", decl["min"], decl["max"]),
        "enum" => decl["values"]
            .as_array()
            .map(|v| v.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("|"))
            .unwrap_or_default(),
        "string" | "seed" => {
            let charset = decl["charset"].as_str().unwrap_or("ascii");
            let seed = if decl["type"] == "seed" { "int or " } else { "" };
            format!("{seed}<={} {charset}", decl["maxLength"])
        }
        "array" => format!(
            "{}..{} x {}",
            decl.get("minItems").and_then(Value::as_u64).unwrap_or(0),
            decl["maxItems"],
            match decl["items"]["type"].as_str().unwrap_or_default() {
                t @ ("int" | "number" | "enum") => format!("{t} {}", range_text(&decl["items"])),
                t => t.to_string(),
            }
        ),
        "tuple" => format!("{} items", decl["items"].as_array().map_or(0, Vec::len)),
        "object" => "table".into(),
        _ => String::new(),
    };
    if decl["nullable"] == true {
        format!("{base}|null")
    } else {
        base
    }
}

/// `openswarm params`: the knob table of a world, with a spec's current values when given.
pub fn table(w: &WorldKnobs, current: Option<&Map<String, Value>>, from: &str) -> String {
    let mut out = format!("{from}: {}\n", w.describe());
    let Some(params) = w.params() else {
        out.push_str(&format!(
            "no typed declaration: put an api 2 manifest.json beside {} (src/docs/VALIDATION.md, \"Typed world parameters\")\n",
            w.source.as_ref().map(|s| s.display().to_string()).unwrap_or_default()
        ));
        return out;
    };
    let cell = |v: &Value| match v {
        Value::Null => "null".to_string(),
        Value::String(s) if s.is_empty() => "\"\"".to_string(),
        Value::String(s) => s.clone(),
        v => v.to_string(),
    };
    let mut rows = vec![["knob", "type", "range", "lab", "current", "meaning"].map(String::from)];
    for (name, decl) in params {
        let lab = cell(&decl["default"]);
        let now = match current.and_then(|c| c.get(name)) {
            Some(v) => format!("{} *", cell(v)),
            None if current.is_some() => lab.clone(),
            None => "-".into(),
        };
        rows.push([
            name.clone(),
            decl["type"].as_str().unwrap_or_default().to_string(),
            range_text(decl),
            lab,
            now,
            decl["doc"].as_str().unwrap_or("-").to_string(),
        ]);
    }
    let widths: Vec<usize> = (0..5)
        .map(|i| rows.iter().map(|r| r[i].chars().count().min(28)).max().unwrap_or(0))
        .collect();
    for r in &rows {
        let mut line = String::new();
        for (i, w) in widths.iter().enumerate() {
            let c: String = r[i].chars().take(28).collect();
            line.push_str(&format!("{c:<w$}  "));
        }
        line.push_str(&r[5]);
        out.push_str(line.trim_end());
        out.push('\n');
    }
    if let Some(c) =
        w.schema.as_ref().and_then(|s| s["constraints"].as_array()).filter(|c| !c.is_empty())
    {
        let shown: Vec<String> = c
            .iter()
            .map(|k| match (k["left"].as_str(), k["op"].as_str(), k["right"].as_str()) {
                (Some(l), Some(op), Some(r)) => format!("{l} {op} {r}"),
                _ => k["op"].as_str().unwrap_or("?").to_string(),
            })
            .collect();
        out.push_str(&format!("constraints: {}\n", shown.join(", ")));
    }
    out.push_str(if current.is_some() {
        "lab = the declared default (the lab's value); current = this spec's value (* set in world.params)\n"
    } else {
        "lab = the declared default (the lab's value); name a spec (or run in a project) for current values\n"
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn catalog_and_builtin_worlds_have_tables() {
        let c = catalog().unwrap().unwrap();
        for key in ["mapnet", "allocator", "spinup", "pixels"] {
            let w = resolve(key, Path::new("/"), Some(&c)).unwrap();
            assert!(w.params().is_some_and(|p| !p.is_empty()), "{key}");
            assert_eq!(w.kind, Kind::Catalog(key.into()));
        }
        let m = resolve("mapnet", Path::new("/"), Some(&c)).unwrap();
        let t =
            table(&m, Some(json!({"inventedPenalty": 4}).as_object().unwrap()), "openswarm.toml");
        let row = t.lines().find(|l| l.starts_with("inventedPenalty")).unwrap();
        assert!(row.contains(" int ") && row.contains("0..100") && row.contains("4 *"), "{row}");
        assert!(t.contains("constraints: towns multiple_of regions"), "{t}");
        let r = resolve("recall", Path::new("/"), Some(&c)).unwrap();
        assert!(r.params().is_some_and(|p| p.contains_key("memory")));
        assert!(table(&r, None, "recall").lines().any(|l| l.starts_with("memory ")));
        let e = resolve("mapnte", Path::new("/"), Some(&c)).unwrap_err().to_string();
        assert!(e.ends_with("did you mean mapnet?"), "{e}");
    }

    #[test]
    fn ranges_read_as_people_write_them() {
        assert_eq!(range_text(&json!({"type": "int", "min": 0, "max": 100})), "0..100");
        assert_eq!(range_text(&json!({"type": "enum", "values": ["mod", "block"]})), "mod|block");
        assert_eq!(
            range_text(
                &json!({"type": "seed", "maxLength": 128, "charset": "ascii", "nullable": true})
            ),
            "int or <=128 ascii|null"
        );
        assert_eq!(
            range_text(
                &json!({"type": "array", "maxItems": 20, "items": {"type": "number", "min": 0, "max": 1}})
            ),
            "0..20 x number 0..1"
        );
    }
}
