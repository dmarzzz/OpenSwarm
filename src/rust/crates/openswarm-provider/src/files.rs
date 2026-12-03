//! Every file the provider opens goes through here. A path is a fixed base (the runs directory)
//! plus checked components: no `..`, no `/`, no hidden names, no symlink at any component below
//! the base (`lstat` on each directory, `O_NOFOLLOW` on the file), and only regular files are
//! read (`O_NONBLOCK` keeps a planted FIFO from blocking the open).
//!
//! **Residual race.** A directory component checked with `lstat` could be swapped for a symlink
//! before the final `open`; `openat` per component would close that, but needs `unsafe` FFI the
//! workspace denies. On dev every host process is one user, so the race needs that user already.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::de::DeserializeOwned;

/// The largest JSON document read whole (a cursor carries the collector's pipeline state).
pub const MAX_JSON: u64 = 64 << 20;
/// How often a JSON document that does not parse is re-read before giving up: the collector
/// renames its files into place, so a failed parse is a file read mid-replace.
const PARSE_TRIES: usize = 5;
const PARSE_BACKOFF: Duration = Duration::from_millis(4);

/// Whether `s` is a run id this provider will look up: 1 to 128 of `[A-Za-z0-9._-]`, not
/// starting with `.`.
pub fn valid_rid(s: &str) -> bool {
    !s.is_empty() &&
        s.len() <= 128 &&
        !s.starts_with('.') &&
        s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// Whether `c` is one safe path component: 1 to 255 of `[A-Za-z0-9._+-]`, not starting with
/// `.` (so never `.` or `..`).
pub fn valid_component(c: &str) -> bool {
    !c.is_empty() &&
        c.len() <= 255 &&
        !c.starts_with('.') &&
        c.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

fn refused(why: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, why)
}

/// The path of `rel` under `base`, every component checked and every directory below `base`
/// required to be a real directory (not a symlink).
pub fn checked_path(base: &Path, rel: &[&str]) -> io::Result<PathBuf> {
    let mut p = base.to_path_buf();
    for (i, c) in rel.iter().enumerate() {
        if !valid_component(c) {
            return Err(refused("an unsafe path component"));
        }
        p.push(c);
        if i + 1 < rel.len() && !fs::symlink_metadata(&p)?.file_type().is_dir() {
            return Err(refused("not a directory"));
        }
    }
    Ok(p)
}

/// Open the regular file `rel` under `base` for reading (see the module docs).
pub fn open_under(base: &Path, rel: &[&str]) -> io::Result<File> {
    let p = checked_path(base, rel)?;
    let f =
        OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(p)?;
    if !f.metadata()?.file_type().is_file() {
        return Err(refused("not a regular file"));
    }
    Ok(f)
}

/// What identifies one version of an atomically replaced file: its inode, mtime and length.
pub type Version = (u64, i64, i64, u64);

/// The version of an open file.
pub fn version(f: &File) -> io::Result<Version> {
    let m = f.metadata()?;
    Ok((m.ino(), m.mtime(), m.mtime_nsec(), m.len()))
}

/// Read the whole of `f`, at most [`MAX_JSON`] bytes.
fn read_capped(f: File) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    f.take(MAX_JSON + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_JSON {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "larger than the JSON cap"));
    }
    Ok(buf)
}

/// Read and parse the JSON file `rel` under `base` with its version. `Ok(None)` when it does
/// not exist. A parse failure is retried with a fresh open a few times (the file may be mid
/// replace), then reported as `InvalidData`.
pub fn read_json<T: DeserializeOwned>(
    base: &Path,
    rel: &[&str],
) -> io::Result<Option<(T, Version)>> {
    let mut last = None;
    for attempt in 0..PARSE_TRIES {
        if attempt > 0 {
            std::thread::sleep(PARSE_BACKOFF);
        }
        let f = match open_under(base, rel) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let v = version(&f)?;
        let buf = read_capped(f)?;
        match serde_json::from_slice(&buf) {
            Ok(t) => return Ok(Some((t, v))),
            Err(e) => last = Some(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{}: {}", rel.join("/"), last.map(|e| e.to_string()).unwrap_or_default()),
    ))
}

/// The whole regular file `rel` under `base`, refused (`InvalidData`) past `cap` bytes.
pub fn read_capped_under(base: &Path, rel: &[&str], cap: u64) -> io::Result<Vec<u8>> {
    let f = open_under(base, rel)?;
    let mut buf = Vec::new();
    f.take(cap + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > cap {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "larger than its cap"));
    }
    Ok(buf)
}

/// Whether `rel` under `base` is a real directory (not a symlink), every component checked.
pub fn is_dir_under(base: &Path, rel: &[&str]) -> io::Result<bool> {
    let p = match checked_path(base, rel) {
        Ok(p) => p,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    match fs::symlink_metadata(p) {
        Ok(m) => Ok(m.file_type().is_dir()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The version of `rel` under `base` without reading it, `None` when it does not exist.
pub fn stat_version(base: &Path, rel: &[&str]) -> io::Result<Option<Version>> {
    match open_under(base, rel) {
        Ok(f) => version(&f).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The run ids under `runs`: real directories (not symlinks) with a valid name.
pub fn list_runs(runs: &Path) -> io::Result<Vec<String>> {
    let mut out = Vec::new();
    for e in fs::read_dir(runs)? {
        let e = e?;
        let Some(name) = e.file_name().to_str().map(String::from) else { continue };
        if valid_rid(&name) && e.file_type()?.is_dir() {
            out.push(name);
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_components() {
        assert!(valid_rid("nanocodex-5-60s"));
        assert!(valid_rid("01JA2B3C4D5E6F7G8H9J0KMNPQ"));
        for bad in ["", ".", "..", ".hidden", "a/b", "a%2Fb", "a b", &"x".repeat(129)] {
            assert!(!valid_rid(bad), "{bad}");
        }
        assert!(valid_component("replay-world-program.log"));
        assert!(!valid_component(".."));
        assert!(!valid_component("a/b"));
    }

    #[test]
    fn symlinks_and_escapes_are_refused() {
        let root = std::env::temp_dir().join(format!("osw-provider-files-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("run/live")).unwrap();
        fs::write(root.join("run/live/row.json"), b"{\"rid\":\"run\"}").unwrap();
        fs::write(root.join("secret"), b"{}").unwrap();
        std::os::unix::fs::symlink(root.join("secret"), root.join("run/live/snapshot.json"))
            .unwrap();
        std::os::unix::fs::symlink(root.join("run/live"), root.join("run/alias")).unwrap();
        let ok: Option<(serde_json::Value, Version)> =
            read_json(&root, &["run", "live", "row.json"]).unwrap();
        assert_eq!(ok.unwrap().0["rid"], "run");
        assert!(open_under(&root, &["run", "live", "snapshot.json"]).is_err());
        assert!(open_under(&root, &["run", "alias", "row.json"]).is_err());
        assert!(open_under(&root, &["run", "..", "secret"]).is_err());
        assert!(open_under(&root, &["run", "live"]).is_err(), "a directory is not a file");
        fs::remove_dir_all(&root).unwrap();
    }
}
