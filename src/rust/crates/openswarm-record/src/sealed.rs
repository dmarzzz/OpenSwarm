//! The sealed-root-file read policy for secret and configuration files a host process opens (an
//! edge secret, a registry pin file, a service credential), as root's composition lays them out: in
//! the **native** profile such a file is owned by uid 0, mode 0440, with a dedicated service-only
//! group, under root-owned ancestors; in **development** it is the operator's own file, mode 0600,
//! under directories nobody else may write. The policy is not for a run's own record files (the
//! writer's own files, read through [`crate::safe`]).
//!
//! The read is an `openat` walk from `/`: every ancestor is opened by one component with
//! `O_NOFOLLOW | O_DIRECTORY` relative to the one before (a symlink anywhere in the path refuses;
//! nothing is resolved by name twice), and judged on its descriptor: a directory, owned by uid 0 or
//! the expected uid, not writable by group or others. The file is opened the same way and judged on
//! its descriptor: a regular file, one link, the expected owner, the exact expected gid and mode,
//! within its size bound. Only then is it read. No `unsafe`: `rustix` wraps the calls.

use std::{
    ffi::OsString,
    os::{fd::OwnedFd, unix::fs::MetadataExt as _},
    path::{Component, Path},
};

use rustix::fs::{Mode, OFlags};

use crate::error::RecordError;

/// Which layout is in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// Root-owned 0440 files with a service group, root-owned ancestors.
    Native,
    /// The operator's own 0600 files.
    Dev,
}

impl Profile {
    /// The profile in force: `OPENSWARM_PROFILE=native` or `dev`; anything else (or nothing) is
    /// `dev`.
    pub fn current() -> Profile {
        match std::env::var("OPENSWARM_PROFILE").as_deref() {
            Ok("native") => Profile::Native,
            _ => Profile::Dev,
        }
    }

    /// The name the manifest records.
    pub fn name(self) -> &'static str {
        match self {
            Profile::Native => "native",
            Profile::Dev => "dev",
        }
    }

    /// The owner a sealed file must have.
    fn owner(self) -> u32 {
        match self {
            Profile::Native => 0,
            Profile::Dev => rustix::process::geteuid().as_raw(),
        }
    }

    /// The mode a sealed file must have.
    fn mode(self) -> u32 {
        match self {
            Profile::Native => 0o440,
            Profile::Dev => 0o600,
        }
    }
}

/// What a sealed file must look like.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expect {
    /// The profile.
    pub profile: Profile,
    /// The exact group the file must have (the service group in native; the operator's in dev).
    /// `None`: not checked.
    pub gid: Option<u32>,
    /// The largest size read.
    pub max: u64,
}

fn refuse(
    path: &Path,
    op: &'static str,
    why: impl Into<String>,
    source: Option<rustix::io::Errno>,
) -> RecordError {
    RecordError::UnsafeFile {
        path: path.to_path_buf(),
        op,
        why: why.into(),
        source: source.map(|e| std::io::Error::from_raw_os_error(e.raw_os_error())),
    }
}

/// Walk `path`'s ancestors from `/` with `openat`, one component at a time, each opened `O_NOFOLLOW
/// | O_DIRECTORY` relative to the one before and judged on its descriptor (a directory owned by uid
/// 0 or `owner`, not writable by group or others). Answers the last ancestor's descriptor and the
/// file's name within it, ready for a no-follow `openat` of the file. `path` is absolute with no
/// `.` or `..`. Reusable: `openswarm-service-auth::sealed` (C10) builds its reader on this walk
/// rather than copying it.
pub fn walk_ancestors(path: &Path, owner: u32) -> Result<(OwnedFd, OsString), RecordError> {
    if !path.is_absolute() {
        return Err(refuse(path, "sealed open", "a sealed file is named by an absolute path", None));
    }
    // O_PATH where it exists (Linux): an ancestor is traversed with search permission alone, so a
    // root-owned 0751 parent that a non-root service may cross but not list is enough; `fstat`
    // (the checks below) and `openat` (the next component, the file) both work on it. Elsewhere
    // (macOS has no O_PATH) O_RDONLY, as before.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let dir_flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = rustix::fs::open("/", dir_flags, Mode::empty())
        .map_err(|e| refuse(Path::new("/"), "sealed open", e.to_string(), Some(e)))?;
    let mut walked = std::path::PathBuf::from("/");
    let components: Vec<Component> = path.components().collect();
    let Some((last, ancestors)) = components.split_last() else {
        return Err(refuse(path, "sealed open", "an empty path", None));
    };
    for c in ancestors {
        let name = match c {
            Component::RootDir => continue,
            Component::Normal(n) => n,
            other => {
                return Err(refuse(
                    path,
                    "sealed open",
                    format!("{other:?} in the path: no `.` or `..` in a sealed path"),
                    None,
                ));
            }
        };
        walked.push(name);
        let next = rustix::fs::openat(&dir, *name, dir_flags, Mode::empty()).map_err(|e| {
            refuse(
                &walked,
                "sealed open",
                // O_NOFOLLOW | O_DIRECTORY on a symlink: ELOOP on Linux, ENOTDIR on macOS
                if matches!(e, rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) {
                    "a symlink or a non-directory in the path".to_string()
                } else {
                    e.to_string()
                },
                Some(e),
            )
        })?;
        let st = rustix::fs::fstat(&next)
            .map_err(|e| refuse(&walked, "sealed fstat", e.to_string(), Some(e)))?;
        let mode = st.st_mode as u32;
        // libc mode constants are u16 on macOS and u32 on Linux.
        #[allow(clippy::unnecessary_cast)]
        if mode & libc::S_IFMT as u32 != libc::S_IFDIR as u32 {
            return Err(refuse(&walked, "sealed fstat", "not a directory", None));
        }
        if st.st_uid != 0 && st.st_uid != owner {
            return Err(refuse(
                &walked,
                "sealed fstat",
                format!("owned by uid {}, not root or uid {owner}", st.st_uid),
                None,
            ));
        }
        if mode & 0o022 != 0 {
            return Err(refuse(
                &walked,
                "sealed fstat",
                format!("mode {:o}: writable by group or others", mode & 0o7777),
                None,
            ));
        }
        dir = next;
    }
    let Component::Normal(name) = last else {
        return Err(refuse(path, "sealed open", "the path names no file", None));
    };
    Ok((dir, name.to_os_string()))
}

/// Judge an opened sealed file on its descriptor: a regular file, one link, the profile's owner,
/// the exact gid (when expected) and mode, within `expect.max` bytes. Reusable with
/// [`walk_ancestors`].
pub fn judge(
    f: &std::fs::File,
    path: &Path,
    expect: Expect,
) -> Result<std::fs::Metadata, RecordError> {
    let owner = expect.profile.owner();
    let m = f.metadata().map_err(|e| RecordError::UnsafeFile {
        path: path.to_path_buf(),
        op: "sealed fstat",
        why: e.to_string(),
        source: Some(e),
    })?;
    if !m.file_type().is_file() {
        return Err(refuse(path, "sealed fstat", "not a regular file", None));
    }
    if m.nlink() != 1 {
        return Err(refuse(
            path,
            "sealed fstat",
            format!("{} names (hard links): a sealed file has one", m.nlink()),
            None,
        ));
    }
    if m.uid() != owner {
        return Err(refuse(
            path,
            "sealed fstat",
            format!(
                "owned by uid {}, not uid {owner} ({} profile)",
                m.uid(),
                expect.profile.name()
            ),
            None,
        ));
    }
    if let Some(g) = expect.gid &&
        m.gid() != g
    {
        return Err(refuse(
            path,
            "sealed fstat",
            format!("group {}, not the expected gid {g}", m.gid()),
            None,
        ));
    }
    let want = expect.profile.mode();
    if m.mode() & 0o7777 != want {
        return Err(refuse(
            path,
            "sealed fstat",
            format!(
                "mode {:o}, not {want:o} ({} profile)",
                m.mode() & 0o7777,
                expect.profile.name()
            ),
            None,
        ));
    }
    if m.len() > expect.max {
        return Err(refuse(
            path,
            "sealed size",
            format!("{} bytes, over the {} byte bound", m.len(), expect.max),
            None,
        ));
    }
    Ok(m)
}

/// Open `path` under the policy ([`walk_ancestors`], a no-follow `openat` of the file, [`judge`])
/// and answer the judged descriptor. `path` is absolute.
pub fn open(path: &Path, expect: Expect) -> Result<std::fs::File, RecordError> {
    let (dir, name) = walk_ancestors(path, expect.profile.owner())?;
    let fd = rustix::fs::openat(
        &dir,
        name.as_os_str(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|e| {
        refuse(
            path,
            "sealed open",
            if e == rustix::io::Errno::LOOP {
                "a symlink is never read as a sealed file".to_string()
            } else {
                e.to_string()
            },
            Some(e),
        )
    })?;
    let f = std::fs::File::from(fd);
    judge(&f, path, expect)?;
    Ok(f)
}

/// Read `path` under the policy. `path` is absolute.
pub fn read(path: &Path, expect: Expect) -> Result<Vec<u8>, RecordError> {
    let f = open(path, expect)?; // judged there
    let mut raw = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(&f, expect.max + 1), &mut raw).map_err(
        |e| RecordError::UnsafeFile {
            path: path.to_path_buf(),
            op: "sealed read",
            why: e.to_string(),
            source: Some(e),
        },
    )?;
    if raw.len() as u64 > expect.max {
        return Err(refuse(path, "sealed size", "grew past its bound while read", None));
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("osr-sealed-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // temp_dir on macOS is the user's own private directory tree; make ours explicitly
        // unwritable by others
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        // ... and reached through /var → /private/var, a symlink the policy refuses: use the real
        // path
        d.canonicalize().unwrap()
    }

    fn dev(max: u64, gid: Option<u32>) -> Expect {
        Expect { profile: Profile::Dev, gid, max }
    }

    #[test]
    fn a_traversable_but_unlistable_ancestor_is_enough_on_linux() {
        if rustix::process::geteuid().is_root() {
            eprintln!("running as root: search permission is never denied, case skipped");
            return;
        }
        // state/ is search-only (0111: no read for anyone, as a root-owned 0751 parent is to a
        // non-root service); the sealed file sits in a private 0700 directory under it
        let d = dir("opath");
        let state = d.join("state");
        let inner = state.join("run");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir(&inner).unwrap();
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o700)).unwrap();
        let p = inner.join("edge.secret");
        std::fs::write(&p, "s3cret").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o111)).unwrap();
        struct Restore(std::path::PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }
        let restore = Restore(state.clone());
        assert!(std::fs::read_dir(&state).is_err(), "state/ must not be listable for this test");
        let got = read(&p, dev(64, None));
        if let Err(e) = &got &&
            e.to_string().contains("writable by group or others")
        {
            eprintln!("{e}: the temp directory's ancestors are not private here; case skipped");
            return;
        }
        if cfg!(any(target_os = "linux", target_os = "android")) {
            // the O_RDONLY walk this replaced failed here with EACCES on state/
            assert_eq!(got.unwrap(), b"s3cret");
        } else {
            // no O_PATH (macOS): ancestors are opened O_RDONLY, as before
            let e = got.unwrap_err();
            assert!(matches!(&e, RecordError::UnsafeFile { op: "sealed open", .. }), "{e}");
        }
        drop(restore);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn profile_names() {
        assert_eq!(Profile::Native.name(), "native");
        assert_eq!(Profile::Dev.name(), "dev");
        assert_eq!(Profile::Native.mode(), 0o440);
        assert_eq!(Profile::Dev.mode(), 0o600);
        assert_eq!(Profile::Native.owner(), 0);
    }

    #[test]
    fn dev_profile_reads_own_0600_files_under_private_ancestors_only() {
        let d = dir("dev");
        let p = d.join("edge.secret");
        std::fs::write(&p, "s3cret").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let gid = std::fs::metadata(&p).unwrap().gid();
        match read(&p, dev(64, Some(gid))) {
            Ok(raw) => assert_eq!(raw, b"s3cret"),
            // a temp directory with a world-writable ancestor (some CI layouts) cannot hold a
            // sealed file
            Err(e) if e.to_string().contains("writable by group or others") => {
                eprintln!("{e}: the temp directory's ancestors are not private here; the positive case is skipped");
                return;
            }
            Err(e) => panic!("{e}"),
        }
        let e = read(&p, dev(64, Some(gid.wrapping_add(1)))).unwrap_err();
        assert!(e.to_string().contains("not the expected gid"), "{e}");
        let e = read(&p, dev(3, None)).unwrap_err();
        assert!(matches!(&e, RecordError::UnsafeFile { op: "sealed size", .. }), "{e}");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        let e = read(&p, dev(64, None)).unwrap_err();
        assert!(e.to_string().contains("mode 644, not 600 (dev profile)"), "{e}");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        // a symlink as the file, a symlink as an ancestor, a hard link, a relative path, a dot-dot
        let link = d.join("link.secret");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        let e = read(&link, dev(64, None)).unwrap_err();
        assert!(e.to_string().contains("symlink"), "{e}");
        std::fs::create_dir(d.join("real")).unwrap();
        std::fs::set_permissions(d.join("real"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::rename(&p, d.join("real/edge.secret")).unwrap();
        std::os::unix::fs::symlink(d.join("real"), d.join("via")).unwrap();
        let e = read(&d.join("via/edge.secret"), dev(64, None)).unwrap_err();
        assert!(e.to_string().contains("a symlink or a non-directory in the path"), "{e}");
        assert!(read(&d.join("real/edge.secret"), dev(64, None)).is_ok());
        if std::fs::hard_link(d.join("real/edge.secret"), d.join("real/twin")).is_ok() {
            let e = read(&d.join("real/edge.secret"), dev(64, None)).unwrap_err();
            assert!(e.to_string().contains("hard links"), "{e}");
            std::fs::remove_file(d.join("real/twin")).unwrap();
        }
        let e = read(Path::new("real/edge.secret"), dev(64, None)).unwrap_err();
        assert!(e.to_string().contains("absolute"), "{e}");
        let e = read(&d.join("real/../real/edge.secret"), dev(64, None)).unwrap_err();
        assert!(e.to_string().contains("no `.` or `..`"), "{e}");
        // an ancestor others may write
        std::fs::set_permissions(d.join("real"), std::fs::Permissions::from_mode(0o777)).unwrap();
        let e = read(&d.join("real/edge.secret"), dev(64, None)).unwrap_err();
        assert!(e.to_string().contains("writable by group or others"), "{e}");
        std::fs::set_permissions(d.join("real"), std::fs::Permissions::from_mode(0o700)).unwrap();
        // the native profile wants root's file under root's directories: ours is refused by owner,
        // at the first ancestor we own or at the file
        let e = read(
            &d.join("real/edge.secret"),
            Expect { profile: Profile::Native, gid: None, max: 64 },
        )
        .unwrap_err();
        let why = e.to_string();
        assert!(
            why.contains("not root or uid 0") || why.contains("not uid 0 (native profile)"),
            "{why}"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}
