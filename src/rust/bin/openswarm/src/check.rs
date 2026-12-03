//! `openswarm check [SPEC]` as one screen: the shared resolver's verdict (`resolved::load`: the
//! spec's rules, knob types and ranges with the nearest knob for a typo, teams against the agent
//! count), plus the custom world's bundle limits. A refusal says what failed, why, and the command
//! or edit that fixes it. Default spec: `./openswarm.toml`.

use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::Value;

use crate::{knobs, resolved};

/// The project file `check`, `params` and `play` read when no spec is named.
pub const PROJECT: &str = "openswarm.toml";

/// The spec a verb reads: the one named, else `./openswarm.toml`.
pub fn spec_path(named: Option<PathBuf>) -> Result<PathBuf> {
    match named {
        Some(p) => Ok(p),
        None if Path::new(PROJECT).is_file() => Ok(PathBuf::from(PROJECT)),
        None => anyhow::bail!(
            "no {PROJECT} here: name a spec (openswarm check path/to/spec.toml), or start a project \
             (openswarm new NAME --from mapnet)"
        ),
    }
}

/// The directory a spec's relative paths start from.
pub fn base_of(spec: &Path) -> PathBuf {
    match spec.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// A refusal: what failed, and the fix.
#[derive(Debug)]
pub struct Refusal {
    pub spec: PathBuf,
    pub what: Vec<String>,
    pub fix: String,
}

impl Refusal {
    /// The one screen, headed by the verb that refused.
    pub fn screen(&self, verb: &str) -> String {
        let mut s = format!("openswarm {verb}: {} is refused\n\n", self.spec.display());
        for w in self.what.iter().take(12) {
            s.push_str(&format!("  {w}\n"));
        }
        s.push_str(&format!("\nfix: {}\n", self.fix));
        s
    }
}

/// The fix for a resolver message about `spec`.
fn fix_for(message: &str, spec: &Path) -> String {
    let at = spec.display();
    // `world.params.KEY: unknown parameter; did you mean "OTHER"?`
    if let Some((head, tail)) = message.split_once(": unknown parameter; did you mean \"") {
        let key = head.rsplit("world.params.").next().unwrap_or(head);
        let other = tail.split('"').next().unwrap_or_default();
        return format!(
            "in {at}, rename world.params.{key} to {other}; every knob: openswarm params {at}"
        );
    }
    if let Some(rest) = message.split("world.params.").nth(1) {
        let key: String =
            rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        if message.contains("unknown parameter") {
            return format!("in {at}, remove world.params.{key}; every knob: openswarm params {at}");
        }
        return format!(
            "in {at}, set world.params.{key} to a value its declaration allows; every knob with its range: \
             openswarm params {at}"
        );
    }
    if message.contains("world.teams") {
        return format!(
            "in {at}, set world.teams = \"1xN\" (or \"KxN\" with K x N = agents.count, or \"all\"), or change agents.count"
        );
    }
    if message.contains("manifest") {
        return "give the world an api 2 manifest.json beside its source (src/docs/VALIDATION.md, \"Typed world parameters\")"
            .into();
    }
    format!("edit {at}; openswarm plan {at} shows every resolved setting (src/docs/VALIDATION.md)")
}

/// What a passed check knows.
#[derive(Debug)]
pub struct Checked {
    pub plan: resolved::ResolvedPlan,
    pub world: Option<knobs::WorldKnobs>,
    pub bundle: Option<(usize, String)>,
    pub notes: Vec<String>,
}

/// Check `path` with the shared resolver and the bundle limits.
pub fn check(
    path: &Path,
    profile: Option<resolved::Profile>,
    manifest: Option<&Path>,
) -> Result<std::result::Result<Checked, Refusal>> {
    let refuse = |what: String| {
        let fix = fix_for(&what, path);
        let what = what.lines().map(str::to_string).collect();
        Ok(Err(Refusal { spec: path.to_path_buf(), what, fix }))
    };
    let plan = match resolved::load(path, profile, manifest) {
        Ok(p) => p,
        Err(e) => return refuse(format!("{e:#}")),
    };
    let catalog = knobs::catalog().ok().flatten();
    let world = knobs::resolve(&plan.spec.world.name, &base_of(path), catalog.as_ref()).ok();
    let mut notes = Vec::new();
    let bundle = match world.as_ref().and_then(knobs::WorldKnobs::dir) {
        Some(dir) if manifest.is_none() => match crate::project::pack_dir(dir) {
            Ok((raw, skipped)) => {
                if !skipped.is_empty() {
                    notes.push(format!(
                        "{} also holds {}: world-pack takes a directory of only .py files and manifest.json",
                        dir.display(),
                        skipped.join(", ")
                    ));
                }
                let digest = openswarm_bundle::parse(&raw)?.digest().as_str().to_string();
                Some((raw.len(), digest))
            }
            Err(e) => {
                return refuse(format!(
                    "the world bundle of {} (its .py files and manifest.json): {e:#}; at most {} files of {} bytes, {} bytes in all",
                    dir.display(),
                    openswarm_bundle::MAX_FILES,
                    openswarm_bundle::MAX_FILE,
                    openswarm_bundle::MAX_BUNDLE
                ))
            }
        },
        _ => None,
    };
    let lock = crate::project::read_lock(&base_of(path));
    let locked =
        lock.as_ref().and_then(|l| l["world"]["bundle_sha256"].as_str().map(str::to_string));
    if let (Some((_, digest)), Some(locked)) = (&bundle, locked) &&
        &locked != digest
    {
        notes.push(format!(
            "the world changed since openswarm.lock ({}... then, {}... now): `openswarm init` re-locks it",
            &locked[..12.min(locked.len())],
            &digest[..12]
        ));
    }
    Ok(Ok(Checked { plan, world, bundle, notes }))
}

/// `openswarm check`: the resolver's JSON line and exit 0, or the refusal screen and exit 1.
pub fn run(
    named: Option<PathBuf>,
    profile: Option<resolved::Profile>,
    manifest: Option<&Path>,
    kit: Option<(&Path, &str)>,
) -> Result<i32> {
    let path = spec_path(named)?;
    let c = match check(&path, profile, manifest)? {
        Ok(c) => c,
        Err(r) => {
            eprint!("{}", r.screen("check"));
            return Ok(1);
        }
    };
    // kits carry no world (WORLD_DRIVES.md): a custom world's declaration is its own manifest
    let world_manifest = match (manifest, c.world.as_ref().and_then(knobs::WorldKnobs::dir)) {
        (Some(path), _) => Some(resolved::read_manifest(path)?),
        (None, Some(dir)) if dir.join("manifest.json").is_file() => {
            Some(resolved::read_manifest(&dir.join("manifest.json"))?)
        }
        _ => None,
    };
    if let Some((kit_manifest, digest)) = kit &&
        let Err(e) = crate::native::kit::check_plan(
            &c.plan,
            kit_manifest,
            digest,
            world_manifest.as_ref(),
        )
    {
        let what = format!("{e:#}");
        let r = Refusal {
            spec: path,
            what: what.lines().map(str::to_string).collect(),
            fix: "use a kit whose pinned limits fit this spec, or shrink the spec (openswarm plan SPEC --kit-manifest ...)"
                .into(),
        };
        eprint!("{}", r.screen("check"));
        return Ok(1);
    }
    for n in &c.notes {
        eprintln!("note: {n}");
    }
    if crate::sweep::declared(&path) {
        eprintln!(
            "note: {} declares [[sweep]] arms; this checked its base arm: openswarm sweep --plan {} checks every arm",
            path.display(),
            path.display()
        );
    }
    let p = &c.plan;
    let mut line = serde_json::json!({"ok": true, "name": p.spec.name,
        "world": p.spec.world.name, "agents": p.spec.agents.count,
        "sandbox": p.spec.sandbox.kind, "profile": p.profile});
    if let Some((bytes, digest)) = &c.bundle {
        line["bundle_bytes"] = Value::from(*bytes);
        line["bundle_sha256"] = Value::from(digest.clone());
    }
    println!("{line}");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_resolver_refusal_gets_its_fix() {
        let s = Path::new("openswarm.toml");
        assert_eq!(
            fix_for("world.params.inventedPenalt: unknown parameter; did you mean \"inventedPenalty\"?", s),
            "in openswarm.toml, rename world.params.inventedPenalt to inventedPenalty; every knob: openswarm params openswarm.toml"
        );
        assert!(fix_for("world.params.inventedPenalty: expected 0 <= value <= 100", s)
            .contains("set world.params.inventedPenalty to a value its declaration allows"));
        assert!(fix_for("world.params.zz: unknown parameter", s).contains("remove world.params.zz"));
        assert!(fix_for("world.teams must be KxN covering all 8 agents, or all", s).contains("1xN"));
        assert!(fix_for("sandbox.kind: no", s).contains("openswarm plan openswarm.toml"));
    }
}
