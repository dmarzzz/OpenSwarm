//! Opening files the gateway must trust without trusting the path: a no-follow `openat` walk from
//! `/` with every ancestor checked, then the file itself checked on its own descriptor (type,
//! owner, link count, mode, size). An attacker who can replace a path component cannot redirect an
//! open; one who cannot write the ancestors cannot replace them at all. Nothing here reads content.

use std::{
    ffi::OsStr,
    fs::File,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

use crate::sys;

/// Who may own a path component.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Root,
    Uid(u32),
    RootOrUid(u32),
}

impl Owner {
    fn allows(self, uid: u32) -> bool {
        match self {
            Owner::Root => uid == 0,
            Owner::Uid(u) => uid == u,
            Owner::RootOrUid(u) => uid == 0 || uid == u,
        }
    }
}

/// What every directory on the way must satisfy.
#[derive(Debug, Clone, Copy)]
pub struct DirRule {
    pub owner: Owner,
    /// Accept a world-writable directory when it is sticky (`/tmp`, `/var/folders/...`): others
    /// can add entries there but cannot rename or remove ours.
    pub allow_sticky: bool,
}

/// What the opened file must satisfy, checked on its descriptor.
#[derive(Debug, Clone, Copy)]
pub struct FileRule {
    pub owner: Owner,
    /// The exact group, when the policy names one.
    pub gid: Option<u32>,
    /// The exact permission bits, when the policy fixes them (`0o440`); else `no_group_other`
    /// applies.
    pub exact_mode: Option<u32>,
    /// `mode & 0o077 == 0`.
    pub no_group_other: bool,
    pub max_size: u64,
}

/// A refused path and the rule it broke. Never the content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsafe {
    pub path: PathBuf,
    pub why: String,
}

fn unsafe_at(path: &Path, why: impl Into<String>) -> Unsafe {
    Unsafe { path: path.to_path_buf(), why: why.into() }
}

/// Walk to `dir` (a directory) and return its descriptor, checking `/` and every component with
/// `rule`. `dir` is canonicalised first (symlinks such as macOS `/var` → `/private/var` are
/// resolved once, up front); after that no component may be a symlink.
pub fn walk(dir: &Path, rule: DirRule) -> Result<File, Unsafe> {
    walk_with(dir, rule, libc::O_RDONLY | libc::O_DIRECTORY)
}

/// [`walk`] for a caller that only opens names inside `dir` (`openat`), never reads or `fsync`s it:
/// the final directory is opened for traversal too (`O_PATH` on Linux), so a root-owned 0711
/// directory such as the native run's `secrets/` (traversable, not listable) admits the service uid
/// that owns one file in it. Every owner and mode check is the same.
pub fn walk_traverse(dir: &Path, rule: DirRule) -> Result<File, Unsafe> {
    walk_with(dir, rule, intermediate_flags())
}

fn walk_with(dir: &Path, rule: DirRule, last_flags: libc::c_int) -> Result<File, Unsafe> {
    let canon =
        std::fs::canonicalize(dir).map_err(|e| unsafe_at(dir, format!("cannot resolve: {e}")))?;
    let mut fd =
        sys::open_root().map_err(|e| unsafe_at(Path::new("/"), format!("cannot open: {e}")))?;
    let mut sofar = PathBuf::from("/");
    check_dir(&fd, &sofar, rule)?;
    let names: Vec<&OsStr> = canon
        .components()
        .filter_map(|c| match c {
            Component::RootDir => None,
            Component::Normal(n) => Some(Ok(n)),
            _ => Some(Err(unsafe_at(&canon, "path is not plain absolute"))),
        })
        .collect::<Result<_, _>>()?;
    for (i, name) in names.iter().enumerate() {
        sofar.push(name);
        // Intermediate components are traversed, not read: a root-owned ancestor such as the native
        // state parent is deliberately 0751 (traversable, not listable), and an `O_RDONLY`
        // open of it fails for a service uid. `O_PATH` (Linux) opens it for traversal only;
        // `fstat` on that descriptor still drives every owner/mode check in `check_dir`.
        // The final directory is opened for reading so callers can `fsync` and enumerate it.
        let flags = if i + 1 < names.len() { intermediate_flags() } else { last_flags };
        let next = sys::openat(&fd, name, flags, 0).map_err(|e| {
            unsafe_at(&sofar, format!("cannot open as a directory without following links: {e}"))
        })?;
        check_dir(&next, &sofar, rule)?;
        fd = next;
    }
    Ok(fd)
}

#[cfg(target_os = "linux")]
fn intermediate_flags() -> libc::c_int {
    libc::O_PATH | libc::O_DIRECTORY
}

#[cfg(not(target_os = "linux"))]
fn intermediate_flags() -> libc::c_int {
    libc::O_RDONLY | libc::O_DIRECTORY
}

fn check_dir(fd: &File, path: &Path, rule: DirRule) -> Result<(), Unsafe> {
    let m = fd.metadata().map_err(|e| unsafe_at(path, format!("cannot stat: {e}")))?;
    if !m.is_dir() {
        return Err(unsafe_at(path, "not a directory"));
    }
    if !rule.owner.allows(m.uid()) {
        return Err(unsafe_at(path, format!("owned by uid {}, not an allowed owner", m.uid())));
    }
    let mode = m.mode();
    let sticky = mode & 0o1000 != 0;
    if mode & 0o022 != 0 && !(rule.allow_sticky && sticky) {
        return Err(unsafe_at(path, "writable by group or others"));
    }
    Ok(())
}

/// Open `name` (one component) inside `dir` with `flags` (`O_NOFOLLOW|O_CLOEXEC` added), creating
/// it `mode` when `flags` has `O_CREAT`.
pub fn open_in(dir: &File, name: &OsStr, flags: libc::c_int, mode: u32) -> std::io::Result<File> {
    sys::openat(dir, name, flags, mode)
}

/// What a checked file is: enough to recognise it later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub nlink: u64,
}

/// Check an opened file against `rule` on its descriptor.
pub fn check_file(f: &File, path: &Path, rule: FileRule) -> Result<Identity, Unsafe> {
    let m = f.metadata().map_err(|e| unsafe_at(path, format!("cannot stat: {e}")))?;
    if !m.is_file() {
        return Err(unsafe_at(path, "not a regular file"));
    }
    if m.nlink() != 1 {
        return Err(unsafe_at(path, format!("link count {} (expected 1)", m.nlink())));
    }
    if !rule.owner.allows(m.uid()) {
        return Err(unsafe_at(path, format!("owned by uid {}, not the expected owner", m.uid())));
    }
    if let Some(g) = rule.gid &&
        m.gid() != g
    {
        return Err(unsafe_at(path, format!("group {} (expected {g})", m.gid())));
    }
    let perm = m.mode() & 0o7777;
    if let Some(x) = rule.exact_mode {
        if perm != x {
            return Err(unsafe_at(path, format!("mode {perm:04o} (expected {x:04o})")));
        }
    } else if rule.no_group_other && perm & 0o077 != 0 {
        return Err(unsafe_at(
            path,
            format!("mode {perm:04o} is readable or writable by group or others"),
        ));
    }
    if m.len() > rule.max_size {
        return Err(unsafe_at(
            path,
            format!("{} bytes, over the {} byte bound", m.len(), rule.max_size),
        ));
    }
    Ok(Identity { dev: m.dev(), ino: m.ino(), size: m.len(), nlink: m.nlink() })
}

/// The identity `name` has in `dir` right now, without following a symlink, for comparison with a
/// held descriptor.
pub fn identity_at(dir: &File, name: &OsStr) -> std::io::Result<(u64, u64)> {
    sys::stat_at(dir, name)
}

/// The effective uid of this process (the owner the gateway's own files are checked against).
pub fn current_uid() -> u32 {
    sys::euid()
}

/// The split of an absolute file path into its directory and final component.
pub fn split(path: &Path) -> Result<(PathBuf, &OsStr), Unsafe> {
    if !path.is_absolute() {
        return Err(unsafe_at(path, "must be an absolute path"));
    }
    let name = path.file_name().ok_or_else(|| unsafe_at(path, "has no file name"))?;
    let dir = path.parent().ok_or_else(|| unsafe_at(path, "has no parent directory"))?;
    Ok((dir.to_path_buf(), name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The native state parent is root-owned 0751: a service uid may traverse it but not list it.
    /// The walk must still reach the leaf (the ledger directory) and return it readable; a 0111
    /// intermediate reproduces the worker's `Permission denied` under the old `O_RDONLY`
    /// traversal for any non-root uid, including the owner.
    #[test]
    fn walk_traverses_an_unlistable_intermediate() {
        let base = crate::testdir::new("safeopen-opath");
        let parent = base.join("parent");
        let leaf = parent.join("ledger");
        std::fs::create_dir_all(&leaf).unwrap();
        std::fs::set_permissions(&leaf, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o111)).unwrap();
        let me = sys::euid();
        let rule = DirRule { owner: Owner::RootOrUid(me), allow_sticky: true };
        let result = walk(&leaf, rule);
        // Restore before asserting so a failure still cleans up.
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        if me == 0 {
            // Root bypasses directory permission bits; the case is only meaningful for a service
            // uid.
            assert!(result.is_ok());
            return;
        }
        #[cfg(target_os = "linux")]
        {
            let dfd = result.expect("an unlistable intermediate is traversable with O_PATH");
            // The leaf is opened for reading: it can be enumerated and synced.
            assert!(std::fs::read_dir(&leaf).is_ok());
            dfd.sync_all().unwrap();
            let f = open_in(&dfd, OsStr::new("f"), libc::O_WRONLY | libc::O_CREAT, 0o600).unwrap();
            drop(f);
            assert!(leaf.join("f").exists());
        }
        #[cfg(not(target_os = "linux"))]
        {
            // macOS has no O_PATH; the development profile never runs under an unlistable parent.
            assert!(result.is_err());
        }
    }

    #[test]
    fn walk_refuses_symlinked_and_foreign_components() {
        let base = crate::testdir::new("safeopen");
        let dir = base.join("d");
        std::fs::create_dir(&dir).unwrap();
        let me = sys::euid();
        let rule = DirRule { owner: Owner::RootOrUid(me), allow_sticky: true };
        assert!(walk(&dir, rule).is_ok());
        std::os::unix::fs::symlink(&dir, base.join("link")).unwrap();
        // The canonical path of a symlink is its target: resolved once, then walked without
        // following.
        assert!(walk(&base.join("link"), rule).is_ok());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = walk(&dir, rule).unwrap_err();
        assert!(err.why.contains("writable by group or others"), "{err:?}");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(walk(&dir, DirRule { owner: Owner::Root, allow_sticky: false }).is_err());
        let f = dir.join("f");
        std::fs::write(&f, "x").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        let dfd = walk(&dir, rule).unwrap();
        let file = open_in(&dfd, OsStr::new("f"), libc::O_RDONLY, 0).unwrap();
        let strict = FileRule {
            owner: Owner::Uid(me),
            gid: None,
            exact_mode: None,
            no_group_other: true,
            max_size: 10,
        };
        assert!(check_file(&file, &f, strict).unwrap_err().why.contains("group or others"));
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(check_file(&file, &f, strict).unwrap().nlink, 1);
        std::fs::hard_link(&f, dir.join("g")).unwrap();
        assert!(check_file(&file, &f, strict).unwrap_err().why.contains("link count 2"));
        std::fs::remove_file(dir.join("g")).unwrap();
        std::os::unix::fs::symlink("f", dir.join("s")).unwrap();
        assert!(
            open_in(&dfd, OsStr::new("s"), libc::O_RDONLY, 0).is_err(),
            "a symlink is never followed"
        );
        assert_eq!(identity_at(&dfd, OsStr::new("f")).unwrap(), {
            let i = check_file(&file, &f, FileRule { no_group_other: false, ..strict }).unwrap();
            (i.dev, i.ino)
        });
        std::fs::remove_dir_all(base).unwrap();
    }
}
