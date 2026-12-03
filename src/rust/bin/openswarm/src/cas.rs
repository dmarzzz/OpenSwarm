//! The local content store: bytes kept by their sha256, so `repeat` resolves a run's spec and
//! world bundle by digest and never by a path or argv the record names.
//!
//! Layout under the root (`$OPENSWARM_CAS`, else `$HOME/.cache/openswarm/cas`, created 0700):
//! `sha256/<hex>` holds the bytes (0444, written beside and renamed into place); `worlds/<hex>/`
//! is a bundle unpacked for a host program (`bundle.json`, its sources and its `manifest.json`).
//! Every read checks the digest again, so a corrupted or swapped entry is refused, not used.
//! `run`, `play --record`, `check`, `build`, `new` and `init` put what they use here.

use std::{
    io::Write as _,
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
};

use anyhow::{bail, Context as _, Result};
use sha2::{Digest as _, Sha256};

/// The largest entry kept or read (a spec is at most 1 MiB, a bundle 512 KiB).
pub const MAX_ENTRY: u64 = 4 << 20;

/// The store's root.
pub fn root() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("OPENSWARM_CAS").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
    Some(PathBuf::from(home).join(".cache/openswarm/cas"))
}

/// A new directory name under `parent`: `<name>-<unix s>`, then `-2`, `-3`, ... when taken.
pub fn fresh_dir(parent: &Path, name: &str) -> PathBuf {
    let s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let first = parent.join(format!("{name}-{s}"));
    if !first.exists() {
        return first;
    }
    (2..).map(|i| parent.join(format!("{name}-{s}-{i}"))).find(|p| !p.exists()).unwrap_or(first)
}

/// The sha256 of `bytes`, 64 lowercase hex.
pub fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// `sha256:<hex>` or `<hex>` to `<hex>`, refused unless 64 lowercase hex.
pub fn hex_of(d: &str) -> Result<&str> {
    let h = d.strip_prefix("sha256:").unwrap_or(d);
    if h.len() != 64 || !h.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
        bail!("{d:?} is not a sha256 digest");
    }
    Ok(h)
}

fn mkdirs(p: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(p)
        .with_context(|| format!("create {}", p.display()))
}

/// Keep `bytes` in the store at `root`; returns their digest. An entry already there is kept.
pub fn put_in(root: &Path, bytes: &[u8]) -> Result<String> {
    if bytes.len() as u64 > MAX_ENTRY {
        bail!("{} bytes is over the content store's {MAX_ENTRY} byte entry bound", bytes.len());
    }
    let d = digest(bytes);
    let dir = root.join("sha256");
    mkdirs(&dir)?;
    let path = dir.join(&d);
    if get_in(root, &d).is_ok() {
        return Ok(d);
    }
    let tmp = dir.join(format!(".{d}.{}.pending", std::process::id()));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("create {}", tmp.display()))?;
    let written = f.write_all(bytes).and_then(|()| f.sync_all());
    drop(f);
    if let Err(e) = written.and_then(|()| {
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444))?;
        std::fs::rename(&tmp, &path)
    }) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {}", path.display()));
    }
    Ok(d)
}

/// The bytes of digest `d` from the store at `root`, checked against `d`.
pub fn get_in(root: &Path, d: &str) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let h = hex_of(d)?;
    let path = root.join("sha256").join(h);
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .with_context(|| format!("sha256:{h} is not in the content store ({})", root.display()))?;
    if !f.metadata()?.is_file() {
        bail!("{}: not a regular file", path.display());
    }
    let mut bytes = Vec::new();
    f.take(MAX_ENTRY + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_ENTRY || digest(&bytes) != h {
        bail!("the content store's entry {} does not hash to its name: refused", path.display());
    }
    Ok(bytes)
}

/// [`put_in`] the default store; `None` (and nothing kept) when there is no store directory.
pub fn put(bytes: &[u8]) -> Option<String> {
    put_in(&root()?, bytes).ok()
}

/// A world bundle unpacked for a host program, from the store at `root`: `worlds/<digest>/` with
/// `bundle.json` (the canonical document, as a world guest's drive holds it), every source file
/// and the bundle's `manifest.json`. Returns the directory and the bundle's `module:Class` entry.
/// The digest is checked on the bytes; an existing directory is rewritten when it differs.
pub fn unpack_bundle_in(root: &Path, d: &str) -> Result<(PathBuf, String)> {
    let raw = get_in(root, d)?;
    let b = openswarm_bundle::parse(&raw).context("the stored bundle does not parse")?;
    let h = hex_of(d)?;
    if b.digest().as_str() != h {
        bail!("the stored bundle's digest {} is not {h}", b.digest().as_str());
    }
    let doc: serde_json::Value = serde_json::from_slice(&raw)?;
    let dir = root.join("worlds").join(h);
    if dir.join("bundle.json").is_file() &&
        std::fs::read(dir.join("bundle.json")).ok().as_deref() == Some(&raw[..])
    {
        return Ok((dir, entry_of(&doc)?));
    }
    let _ = std::fs::remove_dir_all(&dir);
    mkdirs(&dir)?;
    std::fs::write(dir.join("bundle.json"), &raw)?;
    let mut manifest = serde_json::to_string_pretty(&doc["manifest"])?;
    manifest.push('\n');
    std::fs::write(dir.join("manifest.json"), manifest)?;
    for (name, text) in doc["files"].as_object().context("bundle files")? {
        // the bundle parser already refused any name that is not a flat `.py` file name
        std::fs::write(dir.join(name), text.as_str().context("bundle file text")?)?;
    }
    Ok((dir, entry_of(&doc)?))
}

fn entry_of(doc: &serde_json::Value) -> Result<String> {
    Ok(doc["manifest"]["entry"].as_str().context("bundle manifest entry")?.to_string())
}

/// [`unpack_bundle_in`] the default store.
pub fn unpack_bundle(d: &str) -> Result<(PathBuf, String)> {
    unpack_bundle_in(&root().context("no content store: set HOME or OPENSWARM_CAS")?, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("osw-cas-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn entries_are_found_by_digest_and_a_swapped_entry_is_refused() {
        let root = scratch("swap");
        let d = put_in(&root, b"name = \"x\"\n").unwrap();
        assert_eq!(get_in(&root, &d).unwrap(), b"name = \"x\"\n");
        assert_eq!(get_in(&root, &format!("sha256:{d}")).unwrap(), b"name = \"x\"\n");
        let path = root.join("sha256").join(&d);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&path, b"name = \"evil\"\n").unwrap();
        let e = get_in(&root, &d).unwrap_err().to_string();
        assert!(e.contains("does not hash to its name"), "{e}");
        assert!(get_in(&root, "../../etc/passwd").is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
