//! The source an installed `openswarm` carries, so that it needs no checkout (WORLD_UX "Run
//! anywhere"): the host workflow (`src/host`, `src/native*`), the catalog worlds (`src/worlds`),
//! the world SDK (`src/rust/py/openswarm`), the viewer `view` stages and serves (`src/viewer`)
//! and a git bundle of the commit the binary was built from
//! (the kit is built from it on the run host). `build.rs` packs them; here they are written once,
//! content-addressed, under `~/.cache/openswarm/support/<sha256>/` (laid out like a checkout) and
//! `~/.cache/openswarm/source/<commit>.bundle`, and checked by digest on every use.
//!
//! One code path: every binary uses this tree, a developer's included. `OPENSWARM_DEV_ROOT`
//! (`<checkout>/src/rust`) still points the catalog and the SDK at a working tree for development.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use anyhow::{bail, Context, Result};

static SUPPORT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/support.bin"));
const SUPPORT_SHA256: &str = env!("OPENSWARM_SUPPORT_SHA256");
static SOURCE_BUNDLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/source.bundle"));
const SOURCE_BUNDLE_SHA256: &str = env!("OPENSWARM_SOURCE_BUNDLE_SHA256");
/// The commit this binary was built from (`unknown` without git).
pub const COMMIT: &str = env!("OPENSWARM_COMMIT");
/// The kit source id of [`COMMIT`] (sha256 over the tree ids of the paths that enter a kit; see
/// `src/host/oswhost/workflow.py` `kit_source`), or empty when built without git.
pub const KIT_SOURCE: &str = env!("OPENSWARM_KIT_SOURCE");
/// Whether the working tree differed from [`COMMIT`] when this binary was built.
pub const DIRTY: &str = env!("OPENSWARM_SOURCE_DIRTY");

/// `$OPENSWARM_CACHE`, else `$XDG_CACHE_HOME/openswarm`, else `~/.cache/openswarm`.
pub fn cache_dir() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("OPENSWARM_CACHE").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p));
    }
    if let Some(p) = std::env::var_os("XDG_CACHE_HOME").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(p).join("openswarm"));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).context(
        "HOME is not set: set OPENSWARM_CACHE to a directory for the files openswarm carries",
    )?;
    Ok(PathBuf::from(home).join(".cache/openswarm"))
}

fn entries() -> Result<Vec<(&'static str, &'static [u8])>> {
    let mut out = Vec::new();
    let mut b = SUPPORT;
    while !b.is_empty() {
        let take = |b: &mut &'static [u8], n: usize| -> Result<&'static [u8]> {
            if b.len() < n {
                bail!("the support archive in this binary is truncated");
            }
            let (head, rest) = b.split_at(n);
            *b = rest;
            Ok(head)
        };
        let n = u32::from_le_bytes(take(&mut b, 4)?.try_into()?) as usize;
        let rel = std::str::from_utf8(take(&mut b, n)?)?;
        let len = u64::from_le_bytes(take(&mut b, 8)?.try_into()?) as usize;
        let data = take(&mut b, len)?;
        if rel.starts_with('/') || rel.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
            bail!("the support archive names an unsafe path: {rel}");
        }
        out.push((rel, data));
    }
    Ok(out)
}

/// A name no other process uses: `.<what>-<pid>-<nanos>`.
fn unique(parent: &Path, what: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    parent.join(format!(".{what}-{}-{nanos}", std::process::id()))
}

/// `dir`, created 0700 when missing, refused unless it is a directory this user owns that nobody
/// else can write (the tree under it is run as this user's code).
fn private_dir(dir: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if !dir.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
    }
    let m = std::fs::symlink_metadata(dir).with_context(|| dir.display().to_string())?;
    if !m.is_dir() || m.uid() != openswarm_record::effective_uid() || m.mode() & 0o022 != 0 {
        bail!(
            "{} must be a directory you own that only you can write (it holds code openswarm runs).\n\
             fix: chmod go-w {} (or set OPENSWARM_CACHE to a private directory)",
            dir.display(),
            dir.display()
        );
    }
    Ok(())
}

/// Write the tree into a fresh directory beside `dest` and rename it into place (another process
/// may race us to the same content; either copy is the same bytes).
fn publish(dest: &Path, write: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let parent = dest.parent().context("support path has no parent")?;
    let tmp = unique(parent, "tmp");
    std::fs::DirBuilder::new().create(&tmp)?;
    if let Err(e) = write(&tmp) {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    match std::fs::rename(&tmp, dest) {
        Ok(()) => Ok(()),
        Err(_) if dest.exists() => {
            let _ = std::fs::remove_dir_all(&tmp);
            Ok(())
        }
        Err(e) => Err(e).with_context(|| format!("installing {}", dest.display())),
    }
}

/// The materialized tree holds exactly the archive's files with the archive's bytes: nothing
/// edited, nothing added (a planted module or `__pycache__` would run), no symlink. Anything else
/// is replaced, never used.
fn intact(root: &Path, files: &[(&str, &[u8])]) -> bool {
    let want: std::collections::BTreeMap<&str, &[u8]> = files.iter().copied().collect();
    let mut seen = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { return false };
        for e in entries {
            let Ok(e) = e else { return false };
            let Ok(kind) = e.file_type() else { return false };
            let path = e.path();
            if kind.is_dir() {
                stack.push(path);
                continue;
            }
            let Some(rel) = path.strip_prefix(root).ok().and_then(Path::to_str) else {
                return false;
            };
            match want.get(rel) {
                Some(data) if kind.is_file() => {
                    if !std::fs::read(&path).is_ok_and(|b| b.as_slice() == *data) {
                        return false;
                    }
                    seen += 1;
                }
                _ => return false,
            }
        }
    }
    seen == want.len()
}

/// The materialized tree: `<root>/src/host`, `<root>/src/worlds`, `<root>/src/rust/py/openswarm`,
/// ...
pub fn root() -> Result<PathBuf> {
    static ROOT: OnceLock<std::result::Result<PathBuf, String>> = OnceLock::new();
    ROOT.get_or_init(|| materialize().map_err(|e| format!("{e:#}")))
        .clone()
        .map_err(|e| anyhow::anyhow!(e))
}

fn materialize() -> Result<PathBuf> {
    materialize_in(&cache_dir()?)
}

fn materialize_in(cache: &Path) -> Result<PathBuf> {
    let files = entries()?;
    private_dir(cache)?;
    let support = cache.join("support");
    private_dir(&support)?;
    let dest = support.join(SUPPORT_SHA256);
    if dest.is_dir() && intact(&dest, &files) {
        return Ok(dest);
    }
    if dest.exists() || std::fs::symlink_metadata(&dest).is_ok() {
        // moved aside, not deleted in place: a process already running from it keeps its files
        let stale = unique(&support, "stale");
        std::fs::rename(&dest, &stale)
            .with_context(|| format!("replacing the altered {}", dest.display()))?;
        let _ = std::fs::remove_dir_all(&stale);
        let _ = std::fs::remove_file(&stale);
    }
    publish(&dest, |tmp| {
        for (rel, data) in &files {
            let path = tmp.join(rel);
            std::fs::create_dir_all(path.parent().context("file without parent")?)?;
            std::fs::write(&path, data)?;
        }
        Ok(())
    })?;
    if !intact(&dest, &files) {
        bail!("{} does not match the files in this binary", dest.display());
    }
    Ok(dest)
}

/// The world SDK's import root (`.../py/openswarm/src`, which holds the `openswarm` package).
pub fn sdk() -> Result<PathBuf> {
    Ok(root()?.join("src/rust/py/openswarm/src"))
}

/// The git bundle of [`COMMIT`], or `None` when this binary was built without git.
pub fn source_bundle() -> Result<Option<PathBuf>> {
    if SOURCE_BUNDLE.is_empty() || COMMIT.len() != 40 {
        return Ok(None);
    }
    let cache = cache_dir()?;
    private_dir(&cache)?;
    let parent = cache.join("source");
    private_dir(&parent)?;
    let dest = parent.join(format!("{COMMIT}.bundle"));
    let ok =
        |p: &Path| std::fs::read(p).is_ok_and(|b| crate::cas::digest(&b) == SOURCE_BUNDLE_SHA256);
    if !ok(&dest) {
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = unique(&parent, "bundle");
        // a new file only: never through a name someone planted
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| tmp.display().to_string())?;
        f.write_all(SOURCE_BUNDLE)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &dest)?;
        if !ok(&dest) {
            bail!("{} does not match the bundle in this binary", dest.display());
        }
    }
    Ok(Some(dest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_archive_holds_the_host_workflow_the_catalog_and_the_sdk() {
        let names: Vec<&str> = entries().unwrap().into_iter().map(|(n, _)| n).collect();
        for want in [
            "src/host/openswarm-host",
            "src/host/oswhost/deploy.py",
            "src/host/worker/build_kit.sh",
            "src/native/registration.example.toml",
            "src/native-lifecycle-diagnostics/verify_native.py",
            "src/worlds/catalog.toml",
            "src/rust/py/openswarm/src/openswarm/host.py",
            "src/viewer/tap/osviz.py",
            "src/viewer/vendor.json",
            "src/viewer/web/vendor/three/three.module.js",
        ] {
            assert!(names.contains(&want), "{want} is not carried");
        }
        assert!(!names.iter().any(|n| n.contains("/tests/")), "tests are not carried");
    }

    #[test]
    fn a_materialized_tree_that_was_edited_is_replaced() {
        let dir = std::env::temp_dir().join(format!("osw-support-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let files = entries().unwrap();
        let root = materialize_in(&dir).unwrap();
        assert!(intact(&root, &files));
        std::fs::write(root.join("src/worlds/catalog.toml"), "planted").unwrap();
        assert!(!intact(&root, &files));
        let again = materialize_in(&dir).unwrap();
        assert_eq!(again, root);
        assert!(intact(&again, &files));
        // an added file (a module that would shadow the stdlib, a stale bytecode cache) is refused
        // too
        std::fs::write(root.join("src/host/json.py"), "planted").unwrap();
        assert!(!intact(&root, &files));
        assert!(intact(&materialize_in(&dir).unwrap(), &files));
        // a cache directory others can write is refused
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(materialize_in(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
