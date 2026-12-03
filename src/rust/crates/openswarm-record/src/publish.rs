//! Durable publication of a record's terminal files and the checks a run must pass before it may
//! say it completed (ADR `src/docs/RUST_RECORDING.md`). [`publish`] writes a file as the legacy
//! journal's `write_once` did: a temporary beside it, written and fsynced, renamed into place, the
//! directory fsynced. [`run_files`] digests every file of the run directory through no-follow
//! regular-file opens (a symlink or FIFO planted in the run directory is a refusal, never skipped).
//! Every destination is reached through its parent directory's verified descriptor ([`open_dir`],
//! an `openat` walk that follows no symlink), kept for the create, the rename and the fsync, never
//! the pathname again. [`final_state`] reads `final.json` strictly. [`crate::ledger::ledger`] reads
//! the gateway's reconciliation through [`crate::ledger`]. [`seal`] puts the digests in the
//! manifest, publishes it and then the report; a run whose seal fails has no manifest that says
//! `ok`.

use std::{
    collections::BTreeMap,
    io::{Read as _, Write as _},
    os::fd::OwnedFd,
    path::{Component, Path, PathBuf},
};

use rustix::fs::{AtFlags, Mode, OFlags};

use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::{
    error::RecordError,
    files,
    safe::{self, Budget},
};

/// The largest single file digested in a run directory (a client log is capped far below this).
pub const MAX_RUN_FILE: u64 = 1 << 30;

fn durability(path: &Path, op: &'static str) -> impl FnOnce(std::io::Error) -> RecordError {
    let path = path.to_path_buf();
    move |source| RecordError::Durability { path, op, source }
}

/// Flags for an intermediate directory of the [`open_dir`] walk: `O_PATH` where it exists (Linux),
/// so an ancestor is traversed with search (`x`) permission alone, never read: a root-owned 0751
/// state parent that a non-root service may cross but not list is enough. `fstat` and `openat`
/// both work on an `O_PATH` descriptor. Elsewhere (macOS has no `O_PATH`) `O_RDONLY`, as before.
#[cfg(any(target_os = "linux", target_os = "android"))]
const TRAVERSE: OFlags =
    OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const TRAVERSE: OFlags =
    OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

/// Flags for the directory [`open_dir`] answers: `O_RDONLY`, so the caller can `fsync` it and
/// enumerate it (an `O_PATH` descriptor can do neither).
const LEAF: OFlags =
    OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

/// Open a directory by an `openat` walk from `/`: every component opened `O_DIRECTORY | O_NOFOLLOW`
/// relative to the one before, so no symlinked or renamed parent is ever followed. Intermediate
/// components are opened `TRAVERSE` (`O_PATH` on Linux: search permission is enough) and judged
/// a directory on their descriptor; only the final directory is opened `LEAF` (`O_RDONLY`). The
/// descriptor is what publication and log creation use (`openat`, `renameat`, `fsync` on it),
/// never the pathname again. `path` is made absolute; no `.` or `..`. (Ownership and mode are not
/// judged here; [`crate::sealed::walk_ancestors`] does that for sealed files.)
pub fn open_dir(path: &Path) -> Result<OwnedFd, RecordError> {
    let abs = std::path::absolute(path).map_err(|e| RecordError::UnsafeFile {
        path: path.to_path_buf(),
        op: "open directory",
        why: e.to_string(),
        source: Some(e),
    })?;
    let errno = |p: &Path, e: rustix::io::Errno| RecordError::UnsafeFile {
        path: p.to_path_buf(),
        op: "open directory",
        why: if matches!(e, rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) {
            "a symlink or a non-directory in the path".to_string()
        } else {
            e.to_string()
        },
        source: Some(std::io::Error::from_raw_os_error(e.raw_os_error())),
    };
    // every component is judged before anything is opened: no `.` or `..` anywhere
    let mut names = Vec::new();
    for c in abs.components() {
        match c {
            Component::RootDir => {}
            Component::Normal(n) => names.push(n),
            other => {
                return Err(RecordError::UnsafeFile {
                    path: abs.clone(),
                    op: "open directory",
                    why: format!("{other:?} in the path: no `.` or `..`"),
                    source: None,
                });
            }
        }
    }
    let flags_for = |last: bool| if last { LEAF } else { TRAVERSE };
    let mut dir = rustix::fs::open("/", flags_for(names.is_empty()), Mode::empty())
        .map_err(|e| errno(Path::new("/"), e))?;
    let mut walked = PathBuf::from("/");
    for (i, name) in names.iter().enumerate() {
        walked.push(name);
        let last = i + 1 == names.len();
        dir = rustix::fs::openat(&dir, *name, flags_for(last), Mode::empty())
            .map_err(|e| errno(&walked, e))?;
        // the held descriptor is a directory (O_DIRECTORY already demands it; checked on the fd,
        // which `fstat` answers for an O_PATH descriptor too)
        let st = rustix::fs::fstat(&dir).map_err(|e| errno(&walked, e))?;
        if rustix::fs::FileType::from_raw_mode(st.st_mode) != rustix::fs::FileType::Directory {
            return Err(errno(&walked, rustix::io::Errno::NOTDIR));
        }
    }
    Ok(dir)
}

fn split(path: &Path) -> Result<(PathBuf, String), RecordError> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty());
    let Some(name) = name else {
        return Err(RecordError::UnsafeFile {
            path: path.to_path_buf(),
            op: "create",
            why: "no file name".into(),
            source: None,
        });
    };
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    Ok((dir, name))
}

fn os_err(e: rustix::io::Errno) -> std::io::Error {
    std::io::Error::from_raw_os_error(e.raw_os_error())
}

/// Create `path` as a new regular file (`O_CREAT | O_EXCL | O_NOFOLLOW | O_NONBLOCK`, `mode`)
/// through its parent's verified descriptor ([`open_dir`]): an existing entry of any kind, or a
/// symlinked parent, refuses.
pub fn create_new(path: &Path, mode: u32) -> Result<std::fs::File, RecordError> {
    let (dir, name) = split(path)?;
    let dir = open_dir(&dir)?;
    let fd = rustix::fs::openat(
        &dir,
        name.as_str(),
        OFlags::WRONLY |
            OFlags::CREATE |
            OFlags::EXCL |
            OFlags::NOFOLLOW |
            OFlags::NONBLOCK |
            OFlags::CLOEXEC,
        Mode::from_raw_mode(mode as rustix::fs::RawMode),
    )
    .map_err(|e| RecordError::Durability {
        path: path.to_path_buf(),
        op: "create",
        source: os_err(e),
    })?;
    Ok(std::fs::File::from(fd))
}

/// fsync a directory, so a new or renamed entry in it is on disk.
pub fn sync_dir(dir: &Path) -> Result<(), RecordError> {
    let d = open_dir(dir)?;
    rustix::fs::fsync(&d).map_err(|e| RecordError::Durability {
        path: dir.to_path_buf(),
        op: "fsync directory",
        source: os_err(e),
    })
}

/// Write `bytes` to `path` durably and atomically through the parent directory's verified
/// descriptor ([`open_dir`], retained for every step): a temporary created new beside it (`openat`
/// with `O_EXCL | O_NOFOLLOW`, 0644), written, fsynced, renamed over `path` (`renameat` on the same
/// descriptor), the directory fsynced. On failure a temporary this call created is removed; a
/// pending file it did not create (a collision) is left as it was, and the collision is the error.
pub fn publish(path: &Path, bytes: &[u8]) -> Result<(), RecordError> {
    let (dir_path, name) = split(path)?;
    let dir = open_dir(&dir_path)?;
    let tmp = format!(".{name}.{}.pending", std::process::id());
    let tmp_path = dir_path.join(&tmp);
    let fd = rustix::fs::openat(
        &dir,
        tmp.as_str(),
        OFlags::WRONLY |
            OFlags::CREATE |
            OFlags::EXCL |
            OFlags::NOFOLLOW |
            OFlags::NONBLOCK |
            OFlags::CLOEXEC,
        Mode::from_raw_mode(0o644 as rustix::fs::RawMode),
    )
    .map_err(|e| RecordError::Durability {
        path: tmp_path.clone(),
        op: "create",
        source: os_err(e),
    })?;
    // from here the temporary is ours: it is removed on any failure below
    let result = (|| {
        let mut f = std::fs::File::from(fd);
        f.write_all(bytes).map_err(durability(&tmp_path, "write"))?;
        f.sync_all().map_err(durability(&tmp_path, "fsync"))?;
        drop(f);
        rustix::fs::renameat(&dir, tmp.as_str(), &dir, name.as_str()).map_err(|e| {
            RecordError::Durability { path: path.to_path_buf(), op: "rename", source: os_err(e) }
        })?;
        rustix::fs::fsync(&dir).map_err(|e| RecordError::Durability {
            path: dir_path.clone(),
            op: "fsync directory",
            source: os_err(e),
        })
    })();
    if result.is_err() &&
        let Err(e) = rustix::fs::unlinkat(&dir, tmp.as_str(), AtFlags::empty()) &&
        e != rustix::io::Errno::NOENT
    {
        eprintln!("openswarm: the pending file {} could not be removed: {e}", tmp_path.display());
    }
    result
}

fn walk(
    root: &Path,
    dir: &Path,
    skip: &[&str],
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), RecordError> {
    let entries = std::fs::read_dir(dir).map_err(|e| RecordError::UnsafeFile {
        path: dir.to_path_buf(),
        op: "read directory",
        why: e.to_string(),
        source: Some(e),
    })?;
    for e in entries {
        let e = e.map_err(|e| RecordError::UnsafeFile {
            path: dir.to_path_buf(),
            op: "read directory",
            why: e.to_string(),
            source: Some(e),
        })?;
        let p = e.path();
        // a skipped entry (a file or a whole directory) is not looked at at all
        if skip.contains(&p.strip_prefix(root).unwrap_or(&p).to_string_lossy().as_ref()) {
            continue;
        }
        // symlink_metadata: a symlink is seen as one, never followed
        let m = std::fs::symlink_metadata(&p).map_err(|e| RecordError::UnsafeFile {
            path: p.clone(),
            op: "lstat",
            why: e.to_string(),
            source: Some(e),
        })?;
        let t = m.file_type();
        if t.is_dir() {
            walk(root, &p, skip, out)?;
        } else if t.is_file() {
            let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().into_owned();
            out.push((rel, p));
        } else {
            let what = if t.is_symlink() { "a symlink" } else { "not a regular file" };
            return Err(RecordError::UnsafeFile {
                path: p,
                op: "lstat",
                why: format!("{what}: a run directory holds regular files and directories only"),
                source: None,
            });
        }
    }
    Ok(())
}

/// The sha256 of every file in the run directory (recursively, by relative path) except `skip`
/// (relative paths of files or whole directories),
/// each opened no-follow and judged a regular file with one name. A symlink, FIFO, device or socket
/// anywhere in the directory refuses the whole digest.
pub fn run_files(run: &Path, skip: &[&str]) -> Result<BTreeMap<String, String>, RecordError> {
    let mut list = Vec::new();
    walk(run, run, skip, &mut list)?;
    let mut out = BTreeMap::new();
    for (rel, path) in list {
        if skip.contains(&rel.as_str()) {
            continue;
        }
        if rel.ends_with(".pending") {
            return Err(RecordError::UnsafeFile {
                path,
                op: "lstat",
                why: "a pending temporary in the run directory: a publication did not finish, or a planted file".into(),
                source: None,
            });
        }
        let mut f = safe::open(&path, MAX_RUN_FILE)?;
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            let n = f.read(&mut buf).map_err(|e| RecordError::UnsafeFile {
                path: path.clone(),
                op: "read",
                why: e.to_string(),
                source: Some(e),
            })?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > MAX_RUN_FILE {
                return Err(RecordError::UnsafeFile {
                    path,
                    op: "read",
                    why: format!("grew past the {MAX_RUN_FILE} byte bound while digested"),
                    source: None,
                });
            }
            h.update(&buf[..n]);
        }
        out.insert(rel, format!("sha256:{}", hex::encode(h.finalize())));
    }
    Ok(out)
}

/// `final.json`, read safely and strictly: present, an object, `state` closed. The closed record's
/// terminal file; a run without it did not complete.
pub fn final_state(run: &Path) -> Result<Value, RecordError> {
    let path = run.join(files::FINAL);
    if !safe::exists(&path) {
        return Err(RecordError::invalid(
            files::FINAL,
            "missing: the game never closed, or its final state was never published",
        ));
    }
    let mut budget = Budget::new(crate::replay::MAX_FINAL);
    let raw = safe::read(&path, crate::replay::MAX_FINAL, &mut budget)?;
    let fin = crate::strict::document(files::FINAL, &raw)?;
    if fin.get("state").and_then(Value::as_str) != Some("closed") {
        return Err(RecordError::field(
            files::FINAL,
            None,
            None,
            "state",
            "not \"closed\": no terminal record",
        ));
    }
    Ok(Value::Object(fin))
}

/// What the live collector owns in a run directory: `live/` and its log, and `archive/` (the
/// archive bundle, written after the seal). It writes them while the run plays and again after it
/// reads the sealed manifest (its last row and snapshot, then the bundle), so a digest of them
/// would be stale as soon as it was taken; they are not part of the record.
pub const COLLECTOR_OWNED: [&str; 3] = ["live", "collector.log", "archive"];

/// Seal the run: digest every file into `manifest.files` (but the manifest, the report and what the
/// collector owns, [`COLLECTOR_OWNED`]), publish `manifest.json`, then
/// `report.md`. If the report cannot be published, the manifest is republished saying so (its
/// `outcome.ok` false) before the error returns, so no manifest claims a completion the record does
/// not have.
pub fn seal(run: &Path, manifest: &Value) -> Result<(), RecordError> {
    let mut m = manifest.clone();
    let skip = [
        files::MANIFEST,
        files::REPORT,
        COLLECTOR_OWNED[0],
        COLLECTOR_OWNED[1],
        COLLECTOR_OWNED[2],
    ];
    m["files"] = json!(run_files(run, &skip)?);
    publish(&run.join(files::MANIFEST), &pretty(&m)?)?;
    if let Err(e) = crate::report::write(run) {
        m["outcome"]["ok"] = json!(false);
        if m["outcome"]["why"].is_null() {
            m["outcome"]["phase"] = json!("record");
            m["outcome"]["why"] = json!(format!("report.md: {e}"));
        }
        publish(&run.join(files::MANIFEST), &pretty(&m)?)?;
        return Err(e);
    }
    Ok(())
}

fn pretty(v: &Value) -> Result<Vec<u8>, RecordError> {
    let mut text = serde_json::to_vec_pretty(v).map_err(|e| RecordError::Durability {
        path: PathBuf::from(files::MANIFEST),
        op: "encode",
        source: std::io::Error::other(e),
    })?;
    text.push(b'\n');
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("osr-publish-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // reached through /var → /private/var on macOS, a symlink the fd walk refuses: the real
        // path
        d.canonicalize().unwrap()
    }

    /// Restores a directory's mode on drop, so a failed assertion still leaves the tree removable.
    struct Restore(PathBuf, u32);
    impl Drop for Restore {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
        }
    }

    #[test]
    fn a_traversable_but_unlistable_ancestor_is_enough_on_linux() {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        if rustix::process::geteuid().is_root() {
            eprintln!("running as root: search permission is never denied, case skipped");
            return;
        }
        // state/ is search-only (0111: no read for anyone, as a root-owned 0751 parent is to a
        // non-root service); state/run is the service's own 0700 run directory
        let d = dir("opath");
        let state = d.join("state");
        let run = state.join("run");
        std::fs::DirBuilder::new().mode(0o755).create(&state).unwrap();
        std::fs::DirBuilder::new().mode(0o700).create(&run).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o111)).unwrap();
        let _restore = Restore(state.clone(), 0o755);
        assert!(std::fs::read_dir(&state).is_err(), "state/ must not be listable for this test");
        let opened = open_dir(&run);
        if cfg!(any(target_os = "linux", target_os = "android")) {
            // the O_RDONLY walk this replaced failed here with EACCES on state/
            let fd = opened.unwrap();
            let st = rustix::fs::fstat(&fd).unwrap();
            let want = std::fs::metadata(&run).unwrap();
            use std::os::unix::fs::MetadataExt as _;
            assert_eq!((st.st_dev as u64, st.st_ino as u64), (want.dev(), want.ino()));
            // the leaf is O_RDONLY: it can be listed and fsynced, and files are created in it
            let mut f = create_new(&run.join("inputs.jsonl"), 0o644).unwrap();
            f.write_all(b"{}\n").unwrap();
            f.sync_all().unwrap();
            sync_dir(&run).unwrap();
            publish(&run.join("config.json"), b"{}\n").unwrap();
            assert_eq!(std::fs::read(run.join("config.json")).unwrap(), b"{}\n");
            assert!(rustix::fs::Dir::read_from(&fd).is_ok());
        } else {
            // no O_PATH (macOS): the walk opens ancestors O_RDONLY, as before
            let e = opened.unwrap_err();
            assert!(matches!(&e, RecordError::UnsafeFile { op: "open directory", .. }), "{e}");
        }
        drop(_restore);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_walk_follows_no_symlinked_ancestor_and_no_dot_dot() {
        use std::os::unix::fs::DirBuilderExt as _;
        let d = dir("walk");
        let leaf = d.join("real").join("leaf");
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&leaf).unwrap();
        assert!(open_dir(&leaf).is_ok());
        // a symlinked intermediate directory is refused, never followed
        std::os::unix::fs::symlink(d.join("real"), d.join("link")).unwrap();
        let e = open_dir(&d.join("link").join("leaf")).unwrap_err();
        assert!(e.to_string().contains("a symlink or a non-directory in the path"), "{e}");
        // a symlink as the final directory is refused too
        std::os::unix::fs::symlink(&leaf, d.join("leaflink")).unwrap();
        let e = open_dir(&d.join("leaflink")).unwrap_err();
        assert!(e.to_string().contains("a symlink or a non-directory in the path"), "{e}");
        // a regular file as an intermediate is refused
        std::fs::write(d.join("file"), b"x").unwrap();
        let e = open_dir(&d.join("file").join("leaf")).unwrap_err();
        assert!(e.to_string().contains("a symlink or a non-directory in the path"), "{e}");
        // `..` anywhere is refused before anything is opened
        let e = open_dir(&d.join("real").join("..").join("real").join("leaf")).unwrap_err();
        assert!(e.to_string().contains("no `.` or `..`"), "{e}");
        // `/` itself opens (the final directory, O_RDONLY)
        assert!(open_dir(Path::new("/")).is_ok());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn publish_is_atomic_and_leaves_nothing_on_failure() {
        let d = dir("atomic");
        let p = d.join("manifest.json");
        publish(&p, b"{}\n").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"{}\n");
        publish(&p, b"{\"a\":1}\n").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"{\"a\":1}\n");
        // a failed rename: a directory sits where the file goes
        let q = d.join("report.md");
        std::fs::create_dir(&q).unwrap();
        let e = publish(&q, b"x").unwrap_err();
        assert!(matches!(&e, RecordError::Durability { op: "rename", .. }), "{e}");
        assert!(std::error::Error::source(&e).is_some());
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(!left.iter().any(|n| n.to_string_lossy().ends_with(".pending")), "{left:?}");
        std::fs::remove_dir(&q).unwrap();
        // a missing parent: refused at the directory walk
        let e = publish(&d.join("missing-dir/x"), b"x").unwrap_err();
        assert!(matches!(&e, RecordError::UnsafeFile { op: "open directory", .. }), "{e}");
        // a symlinked parent is never followed
        std::os::unix::fs::symlink(&d, d.join("via")).unwrap();
        let e = publish(&d.join("via/x"), b"x").unwrap_err();
        assert!(e.to_string().contains("a symlink or a non-directory in the path"), "{e}");
        assert!(!d.join("x").exists());
        // a pending file this call did not create is a collision and is left as it was
        let pending = d.join(format!(".manifest.json.{}.pending", std::process::id()));
        std::fs::write(&pending, "theirs").unwrap();
        let e = publish(&p, b"{\"b\":2}\n").unwrap_err();
        assert!(matches!(&e, RecordError::Durability { op: "create", .. }), "{e}");
        assert_eq!(
            std::fs::read(&pending).unwrap(),
            b"theirs",
            "a pre-existing pending file was removed"
        );
        assert_eq!(std::fs::read(&p).unwrap(), b"{\"a\":1}\n");
        std::fs::remove_file(&pending).unwrap();
        // create_new: a new file through the parent's descriptor; an existing entry or a symlink
        // refuses
        let f = create_new(&d.join("new.log"), 0o600).unwrap();
        drop(f);
        assert!(matches!(
            create_new(&d.join("new.log"), 0o600).unwrap_err(),
            RecordError::Durability { op: "create", .. }
        ));
        std::os::unix::fs::symlink(&p, d.join("planted.log")).unwrap();
        assert!(matches!(
            create_new(&d.join("planted.log"), 0o600).unwrap_err(),
            RecordError::Durability { op: "create", .. }
        ));
        assert_eq!(std::fs::read(&p).unwrap(), b"{\"a\":1}\n");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_seal_leaves_out_what_the_collector_owns() {
        let d = dir("collector");
        std::fs::write(d.join("inputs.jsonl"), "{}\n").unwrap();
        std::fs::create_dir_all(d.join("live/sub")).unwrap();
        std::fs::write(d.join("live/x"), "row").unwrap();
        std::fs::write(d.join("live/sub/y"), "row").unwrap();
        // even what run_files would refuse, the collector's own temporaries and links
        std::fs::write(d.join("live/.snap.1.pending"), "x").unwrap();
        std::os::unix::fs::symlink("/etc/hosts", d.join("live/link")).unwrap();
        std::fs::write(d.join("collector.log"), "up\n").unwrap();
        // the report may refuse a sparse directory; the manifest is published either way
        let _ = seal(&d, &json!({"outcome": {"ok": true}}));
        let m: Value =
            serde_json::from_slice(&std::fs::read(d.join(files::MANIFEST)).unwrap()).unwrap();
        let listed: Vec<&String> = m["files"].as_object().unwrap().keys().collect();
        assert_eq!(listed, ["inputs.jsonl"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn run_files_refuses_symlinks_and_unreadable_entries() {
        let d = dir("files");
        std::fs::create_dir(d.join("logs")).unwrap();
        std::fs::write(d.join("inputs.jsonl"), "{}\n").unwrap();
        std::fs::write(d.join("logs/world.log"), "x").unwrap();
        std::fs::write(d.join("manifest.json"), "{}").unwrap();
        let f = run_files(&d, &["manifest.json"]).unwrap();
        assert_eq!(f.keys().collect::<Vec<_>>(), ["inputs.jsonl", "logs/world.log"]);
        std::fs::write(d.join(".manifest.json.1.pending"), "x").unwrap();
        let e = run_files(&d, &[]).unwrap_err();
        assert!(e.to_string().contains("pending temporary"), "{e}");
        std::fs::remove_file(d.join(".manifest.json.1.pending")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", d.join("logs/planted.log")).unwrap();
        let e = run_files(&d, &[]).unwrap_err();
        assert!(
            matches!(&e, RecordError::UnsafeFile { op: "lstat", .. }) &&
                e.to_string().contains("a symlink"),
            "{e}"
        );
        std::fs::remove_file(d.join("logs/planted.log")).unwrap();
        // an unreadable input to the manifest
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(d.join("inputs.jsonl"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let r = run_files(&d, &[]);
        std::fs::set_permissions(d.join("inputs.jsonl"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        match r {
            Err(e) => assert!(matches!(&e, RecordError::UnsafeFile { op: "open", .. }), "{e}"),
            Ok(_) => {
                eprintln!("running with the right to read mode 000 files: that case is skipped")
            }
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn final_state_gates_completion() {
        let d = dir("final");
        let e = final_state(&d).unwrap_err();
        assert!(e.to_string().starts_with("final.json: missing"), "{e}");
        std::fs::write(d.join("final.json"), "{\"state\":\"open\"}\n").unwrap();
        assert!(final_state(&d).unwrap_err().to_string().contains("not \"closed\""));
        std::fs::write(d.join("final.json"), "{\"state\":\"closed\",\"closeReason\":\"x\"}\n")
            .unwrap();
        assert_eq!(final_state(&d).unwrap()["closeReason"], "x");

        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn seal_publishes_the_manifest_only_over_a_clean_directory() {
        let d = dir("seal");
        std::fs::write(d.join("final.json"), "{\"state\":\"closed\",\"closeReason\":\"x\"}\n")
            .unwrap();
        std::fs::write(d.join(files::BODIES), "{\"call\":2}\n").unwrap();
        let manifest = json!({"outcome": {"ok": true, "phase": "done"}});
        std::os::unix::fs::symlink("/etc/hosts", d.join("events.jsonl")).unwrap();
        let e = seal(&d, &manifest).unwrap_err();
        assert!(e.to_string().contains("a symlink"), "{e}");
        assert!(!d.join("manifest.json").exists() && !d.join("report.md").exists());
        std::fs::remove_file(d.join("events.jsonl")).unwrap();
        seal(&d, &manifest).unwrap();
        let m: Value =
            serde_json::from_slice(&std::fs::read(d.join("manifest.json")).unwrap()).unwrap();
        assert!(m["files"]["final.json"].as_str().unwrap().starts_with("sha256:"));
        assert!(m["files"][files::BODIES].as_str().unwrap().starts_with("sha256:"), "listed");
        assert!(m["files"].get("manifest.json").is_none());
        let report = std::fs::read_to_string(d.join("report.md")).unwrap();
        assert!(report.contains("**Outcome:** ok"), "{report}");
        // the report cannot be published: the manifest no longer says ok
        std::fs::remove_file(d.join("report.md")).unwrap();
        std::fs::create_dir(d.join("report.md")).unwrap();
        let e = seal(&d, &manifest).unwrap_err();
        assert!(matches!(&e, RecordError::Durability { op: "rename", .. }), "{e}");
        let m: Value =
            serde_json::from_slice(&std::fs::read(d.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(m["outcome"]["ok"], false);
        assert!(m["outcome"]["why"].as_str().unwrap().starts_with("report.md: "));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
