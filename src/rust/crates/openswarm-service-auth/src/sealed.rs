//! Root-sealed file reading through verified descriptors.
//!
//! Registration seals run secrets as root-owned `0440` copies under each service's dedicated
//! read-only group, and publishes the deployment descriptor as a root-owned `0444` file. A service
//! reads such a file by walking every ancestor through directory descriptors (`openat` with
//! `O_NOFOLLOW|O_DIRECTORY`, and `O_PATH` on Linux), checking each opened inode, then opening the
//! final name no-follow and checking the opened descriptor: a regular file, one link, the expected
//! owner, group and exact mode, and a bounded size. Every check runs on an opened descriptor, so a
//! path swapped between inspection and use cannot pass. Symbolic links, FIFOs, devices and hard
//! links are refused.
//!
//! The development variant is a clearly separate constructor with a different policy (the current
//! UID, mode `0600`, ancestors below a declared root). It never satisfies the native policy, and
//! the native readers never accept a development file. Contents come back in a [`Secret`] whose
//! `Debug` is redacted, so no error, log or assertion prints secret bytes.
//!
//! This reader proves nothing about the peer that later receives the bytes; the peer-UID checks in
//! this crate are separate. Native assurance remains a Linux deployment property: the file checks
//! are POSIX, but the lifecycle helper and peer policies gate the platform.

use std::{
    ffi::CString,
    fmt,
    fs::File,
    io::{self, Read as _},
    os::{
        fd::{AsFd, BorrowedFd},
        unix::fs::MetadataExt as _,
    },
    path::{Component, Path, PathBuf},
};

use thiserror::Error;

/// The only `unsafe` in this crate: `openat` relative to a retained directory descriptor, and the
/// effective UID query. Both have no preconditions beyond a valid descriptor and a NUL-terminated
/// name; every result is checked by the caller.
mod sys {
    #![allow(unsafe_code)]

    use std::{
        ffi::CStr,
        fs::File,
        io,
        os::fd::{AsRawFd as _, FromRawFd as _},
    };

    /// Open `name` relative to `dir` (or the filesystem root when `dir` is `None` and `name` is
    /// absolute) with `flags | O_CLOEXEC`. The mode argument is unused: no flag here creates.
    pub(super) fn openat(dir: Option<&File>, name: &CStr, flags: i32) -> io::Result<File> {
        let dirfd = dir.map_or(libc::AT_FDCWD, |d| d.as_raw_fd());
        // SAFETY: `name` is NUL-terminated and outlives the call; `dirfd` is `AT_FDCWD` or a
        // descriptor that `dir` keeps open for the call's duration; no flag requests creation, so
        // the mode argument is ignored.
        let fd = unsafe { libc::openat(dirfd, name.as_ptr(), flags | libc::O_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `openat` returned a fresh descriptor that nothing else owns.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    /// Whether `name` below `dir` is a symbolic link, without following or opening it. Used only
    /// to name a refusal precisely after `openat` has already refused the component.
    pub(super) fn is_symlink_at(dir: &File, name: &CStr) -> io::Result<bool> {
        // SAFETY: `libc::stat` is plain data for which all-zero bytes are a valid value; the kernel
        // fills it in full on success and the result is only read after the status check.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `dir` keeps its descriptor open for the call, `name` is NUL-terminated and
        // outlives the call, and `st` is a valid writable `stat` buffer.
        let rc = unsafe {
            libc::fstatat(dir.as_raw_fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW)
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st.st_mode & libc::S_IFMT == libc::S_IFLNK)
    }

    /// The process's effective UID.
    pub(super) fn effective_uid() -> u32 {
        // SAFETY: `geteuid` has no preconditions and cannot fail.
        unsafe { libc::geteuid() }
    }
}

/// Directory-descriptor flags: `O_PATH` where it exists, so a directory is traversed without read
/// permission on it; `O_RDONLY` elsewhere. `fstat` works on both.
#[cfg(target_os = "linux")]
const DIR_FLAGS: i32 = libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW;
#[cfg(not(target_os = "linux"))]
const DIR_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;

/// Final-file flags: no-follow, and non-blocking so an unexpected FIFO or device never blocks the
/// open before its type is refused.
const FILE_FLAGS: i32 = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;

/// Permission bits that no trusted ancestor may carry: group or other write.
const ANCESTOR_FORBIDDEN: u32 = 0o022;

/// Bytes read from a sealed file. `Debug` is redacted and there is no `Display`; the bytes are
/// reachable only through [`Secret::expose`]. The buffer is overwritten on drop (best effort: the
/// compiler is not obliged to keep the writes).
pub struct Secret(Vec<u8>);

impl Secret {
    /// Wrap already-read bytes.
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// The bytes. Callers must not log or format them.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }

    /// The length in bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the file was empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(redacted)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&self.0);
    }
}

/// Which policy a [`SealedReader`] enforces. Callers must preserve it in their evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SealedProfile {
    /// Root-owned ancestors from the filesystem root; a root-owned file with an exact group and
    /// mode.
    Native,
    /// The current UID's own `0600` file below a declared root; no native claim.
    Development,
}

/// What a check was examining when it refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SealedItem {
    /// An ancestor directory, including the declared root.
    Directory,
    /// The final file.
    File,
}

impl fmt::Display for SealedItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Directory => "directory",
            Self::File => "file",
        })
    }
}

/// Typed refusals. Each carries the operation's path and, for OS failures, the source error. No
/// variant carries file contents.
#[derive(Debug, Error)]
pub enum SealedError {
    /// The root must be absolute and the name relative; neither may contain `.`, `..`, empty
    /// components or NUL bytes.
    #[error("sealed path {path} is not absolute and canonical")]
    PathNotCanonical {
        /// Offending path.
        path: PathBuf,
    },
    /// `openat` failed for a reason other than a refused symbolic link.
    #[error("cannot open sealed {item} {path}: {source}")]
    Open {
        /// What was being opened.
        item: SealedItem,
        /// Path being opened.
        path: PathBuf,
        /// Original OS error.
        #[source]
        source: io::Error,
    },
    /// A component or the final name is a symbolic link (`ELOOP` under `O_NOFOLLOW`).
    #[error("sealed {item} {path} is a symbolic link")]
    Symlink {
        /// What was being opened.
        item: SealedItem,
        /// Path of the link.
        path: PathBuf,
    },
    /// `fstat` on the opened descriptor failed.
    #[error("cannot stat sealed {item} {path}: {source}")]
    Stat {
        /// What was being examined.
        item: SealedItem,
        /// Examined path.
        path: PathBuf,
        /// Original OS error.
        #[source]
        source: io::Error,
    },
    /// An ancestor is not a directory.
    #[error("sealed directory {path} is not a directory")]
    NotDirectory {
        /// Examined path.
        path: PathBuf,
    },
    /// The final descriptor is not a regular file (a FIFO, device, socket or directory).
    #[error("sealed file {path} is not a regular file")]
    NotRegularFile {
        /// Examined path.
        path: PathBuf,
    },
    /// The owner differs from the policy.
    #[error("sealed {item} {path} is owned by UID {actual}, expected {expected}")]
    Owner {
        /// What was being examined.
        item: SealedItem,
        /// Examined path.
        path: PathBuf,
        /// Required owner.
        expected: u32,
        /// Actual owner.
        actual: u32,
    },
    /// A service directory is group-writable or accessible to others.
    #[error("sealed directory {path} is group-writable or accessible to others (mode {mode:04o})")]
    DirectoryExposed {
        /// Examined path.
        path: PathBuf,
        /// Actual permission bits.
        mode: u32,
    },
    /// The path no longer names the directory that was verified and retained.
    #[error("sealed directory {path} no longer names the verified directory")]
    IdentityChanged {
        /// Examined path.
        path: PathBuf,
    },
    /// An ancestor is group- or other-writable.
    #[error("sealed directory {path} is group- or other-writable (mode {mode:04o})")]
    AncestorWritable {
        /// Examined path.
        path: PathBuf,
        /// Actual permission bits.
        mode: u32,
    },
    /// The file's group differs from the policy.
    #[error("sealed file {path} has GID {actual}, expected {expected}")]
    Group {
        /// Examined path.
        path: PathBuf,
        /// Required group.
        expected: u32,
        /// Actual group.
        actual: u32,
    },
    /// The file's permission bits are not exactly the policy's.
    #[error("sealed file {path} has mode {actual:04o}, expected exactly {expected:04o}")]
    Mode {
        /// Examined path.
        path: PathBuf,
        /// Required bits.
        expected: u32,
        /// Actual bits.
        actual: u32,
    },
    /// The file has more than one hard link.
    #[error("sealed file {path} has {links} links, expected exactly one")]
    Links {
        /// Examined path.
        path: PathBuf,
        /// Actual link count.
        links: u64,
    },
    /// The file holds more than the caller's bound.
    #[error("sealed file {path} is larger than {max} bytes")]
    TooLarge {
        /// Examined path.
        path: PathBuf,
        /// Caller's bound.
        max: usize,
    },
    /// Reading the opened descriptor failed.
    #[error("cannot read sealed file {path}: {source}")]
    Read {
        /// Examined path.
        path: PathBuf,
        /// Original OS error.
        #[source]
        source: io::Error,
    },
}

/// The checks one reader applies. Constructed only by the named constructors (and tests).
#[derive(Clone, Copy, Debug)]
struct Policy {
    profile: SealedProfile,
    /// Required owner of the file and of every checked ancestor.
    owner: u32,
    /// A second owner accepted for ancestors only (root, in development).
    ancestor_alt_owner: Option<u32>,
    /// Required group of the file, when the policy fixes one.
    group: Option<u32>,
    /// Exact permission bits of the file.
    mode: u32,
}

/// A reader bound to one declared root and one policy.
///
/// Reads are independent: each walks the ancestors again from fresh descriptors, so a reader may
/// be kept and reused. Failures are typed in [`SealedError`]; nothing is cached across calls.
#[derive(Clone, Debug)]
pub struct SealedReader {
    root: PathBuf,
    policy: Policy,
}

impl SealedReader {
    /// A native run-secret reader: every ancestor from `/` root-owned and not group/other-writable;
    /// the file root-owned, GID exactly `group`, mode exactly `0440`, one link.
    pub fn run_secret(root: impl Into<PathBuf>, group: u32) -> Result<Self, SealedError> {
        Self::native(root.into(), Some(group), 0o440)
    }

    /// A native public-descriptor reader: the same ancestors; the file `root:root`, mode exactly
    /// `0444`, one link. The descriptor holds no secret, but it is read through the same sealed
    /// path so a planted or swapped copy is refused.
    pub fn public_descriptor(root: impl Into<PathBuf>) -> Result<Self, SealedError> {
        Self::native(root.into(), Some(0), 0o444)
    }

    /// A development reader for the current effective UID: the declared root and every component
    /// below it owned by this UID or root and not group/other-writable; the file owned by this UID,
    /// mode exactly `0600`, one link. Ancestors above the declared root are not examined. This
    /// profile never upgrades itself to [`SealedProfile::Native`].
    pub fn development_current(root: impl Into<PathBuf>) -> Result<Self, SealedError> {
        let root = root.into();
        check_root(&root)?;
        let uid = sys::effective_uid();
        let policy = Policy {
            profile: SealedProfile::Development,
            owner: uid,
            ancestor_alt_owner: Some(0),
            group: None,
            mode: 0o600,
        };
        Ok(Self { root, policy })
    }

    fn native(root: PathBuf, group: Option<u32>, mode: u32) -> Result<Self, SealedError> {
        check_root(&root)?;
        let policy = Policy {
            profile: SealedProfile::Native,
            owner: 0,
            ancestor_alt_owner: None,
            group,
            mode,
        };
        Ok(Self { root, policy })
    }

    /// The policy in force.
    pub fn profile(&self) -> SealedProfile {
        self.policy.profile
    }

    /// The declared root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Read `name` (relative to the root) of at most `max` bytes.
    ///
    /// Every ancestor and the file are checked on opened descriptors as described in the module
    /// documentation. At most `max + 1` bytes are read; a larger file is refused as
    /// [`SealedError::TooLarge`] and its bytes are discarded. An empty file is returned as an
    /// empty [`Secret`]; minimum-length rules belong to the caller's format.
    pub fn read(&self, name: &Path, max: usize) -> Result<Secret, SealedError> {
        let (dirs, file_name) = split_name(name)?;
        let (mut dir, mut path) = self.open_root()?;
        for component in dirs {
            (dir, path) = self.descend(dir, path, component)?;
        }
        let path = path.join(file_name);
        let name = c_name(file_name.as_encoded_bytes(), &path)?;
        let file = sys::openat(Some(&dir), &name, FILE_FLAGS)
            .map_err(|e| open_error(SealedItem::File, path.clone(), e))?;
        self.check_file(&file, &path)?;
        // sized once: a growing buffer would leave un-zeroed copies of the secret behind on realloc
        let mut bytes = Vec::with_capacity(max + 1);
        (&file)
            .take(max as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|source| SealedError::Read { path: path.clone(), source })?;
        if bytes.len() > max {
            drop(Secret(bytes));
            return Err(SealedError::TooLarge { path, max });
        }
        Ok(Secret(bytes))
    }

    /// Open the declared root as a checked directory descriptor: natively by walking every
    /// component from `/`, in development by opening the root itself.
    fn open_root(&self) -> Result<(File, PathBuf), SealedError> {
        match self.policy.profile {
            SealedProfile::Native => {
                let root = sys::openat(None, c"/", DIR_FLAGS)
                    .map_err(|e| open_error(SealedItem::Directory, PathBuf::from("/"), e))?;
                let mut path = PathBuf::from("/");
                self.check_directory(&root, &path)?;
                let mut dir = root;
                for component in self.root.components().skip(1) {
                    (dir, path) = self.descend(dir, path, component.as_os_str())?;
                }
                Ok((dir, path))
            }
            SealedProfile::Development => {
                let name = c_name(self.root.as_os_str().as_encoded_bytes(), &self.root)?;
                let dir = sys::openat(None, &name, DIR_FLAGS)
                    .map_err(|e| open_error(SealedItem::Directory, self.root.clone(), e))?;
                self.check_directory(&dir, &self.root)?;
                Ok((dir, self.root.clone()))
            }
        }
    }

    /// Open one more component below `dir` and check it as an ancestor.
    fn descend(
        &self,
        dir: File,
        path: PathBuf,
        component: &std::ffi::OsStr,
    ) -> Result<(File, PathBuf), SealedError> {
        let (next, next_path) = open_child(&dir, &path, component)?;
        self.check_directory(&next, &next_path)?;
        Ok((next, next_path))
    }

    fn check_directory(&self, dir: &File, path: &Path) -> Result<(), SealedError> {
        let meta = dir.metadata().map_err(|source| SealedError::Stat {
            item: SealedItem::Directory,
            path: path.to_path_buf(),
            source,
        })?;
        if !meta.is_dir() {
            return Err(SealedError::NotDirectory { path: path.to_path_buf() });
        }
        let uid = meta.uid();
        if uid != self.policy.owner && Some(uid) != self.policy.ancestor_alt_owner {
            return Err(SealedError::Owner {
                item: SealedItem::Directory,
                path: path.to_path_buf(),
                expected: self.policy.owner,
                actual: uid,
            });
        }
        let mode = meta.mode() & 0o7777;
        if mode & ANCESTOR_FORBIDDEN != 0 {
            return Err(SealedError::AncestorWritable { path: path.to_path_buf(), mode });
        }
        Ok(())
    }

    fn check_file(&self, file: &File, path: &Path) -> Result<(), SealedError> {
        let meta = file.metadata().map_err(|source| SealedError::Stat {
            item: SealedItem::File,
            path: path.to_path_buf(),
            source,
        })?;
        if !meta.is_file() {
            return Err(SealedError::NotRegularFile { path: path.to_path_buf() });
        }
        if meta.nlink() != 1 {
            return Err(SealedError::Links { path: path.to_path_buf(), links: meta.nlink() });
        }
        if meta.uid() != self.policy.owner {
            return Err(SealedError::Owner {
                item: SealedItem::File,
                path: path.to_path_buf(),
                expected: self.policy.owner,
                actual: meta.uid(),
            });
        }
        if let Some(expected) = self.policy.group &&
            meta.gid() != expected
        {
            return Err(SealedError::Group {
                path: path.to_path_buf(),
                expected,
                actual: meta.gid(),
            });
        }
        let mode = meta.mode() & 0o7777;
        if mode != self.policy.mode {
            return Err(SealedError::Mode {
                path: path.to_path_buf(),
                expected: self.policy.mode,
                actual: mode,
            });
        }
        Ok(())
    }
}

/// Open `component` below `dir` as a directory descriptor, without checking its inode.
fn open_child(
    dir: &File,
    path: &Path,
    component: &std::ffi::OsStr,
) -> Result<(File, PathBuf), SealedError> {
    let next_path = path.join(component);
    let name = c_name(component.as_encoded_bytes(), &next_path)?;
    let next = sys::openat(Some(dir), &name, DIR_FLAGS).map_err(|e| {
        // `O_NOFOLLOW|O_DIRECTORY` refuses a symbolic link with ENOTDIR on macOS, and on Linux
        // too under `O_PATH`; name the refusal precisely (the decision is already made)
        if e.raw_os_error() == Some(libc::ENOTDIR) &&
            sys::is_symlink_at(dir, &name).unwrap_or(false)
        {
            SealedError::Symlink { item: SealedItem::Directory, path: next_path.clone() }
        } else {
            open_error(SealedItem::Directory, next_path.clone(), e)
        }
    })?;
    Ok((next, next_path))
}

/// A service directory reached through the native ancestor walk and retained as a descriptor.
///
/// Every ancestor from `/` is root-owned and not group/other-writable; the directory itself is
/// owned by the service UID, not group-writable and closed to others. The descriptor pins the
/// verified inode: operations that must stay bound to it go through [`TrustedDir::as_fd`] (on
/// Linux, `/proc/self/fd/N/<name>` resolves through it), and [`TrustedDir::verify_identity`]
/// re-checks that the path still names it.
#[derive(Debug)]
pub struct TrustedDir {
    file: File,
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl TrustedDir {
    /// Retain a public registry directory after walking every component from `/`. Every
    /// component, including this directory, must be root-owned and not group/other writable.
    /// Read and search permission for other roles is intentional: the registry contains public
    /// descriptors, while secrets and service endpoints use their separate restrictive policies.
    pub fn public_registry(path: &Path) -> Result<Self, SealedError> {
        let reader = SealedReader::native(path.to_path_buf(), None, 0)?;
        let (file, path) = reader.open_root()?;
        let meta = file.metadata().map_err(|source| SealedError::Stat {
            item: SealedItem::Directory,
            path: path.clone(),
            source,
        })?;
        Ok(Self { file, path, dev: meta.dev(), ino: meta.ino() })
    }

    /// Walk to `path` natively and check the final directory for `owner`. `path` must be absolute
    /// and canonical, and not `/` itself.
    pub fn native(path: &Path, owner: u32) -> Result<Self, SealedError> {
        check_root(path)?;
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(SealedError::PathNotCanonical { path: path.to_path_buf() });
        };
        let reader = SealedReader::native(parent.to_path_buf(), None, 0)?;
        let (parent_dir, parent_path) = reader.open_root()?;
        let (file, path) = open_child(&parent_dir, &parent_path, name)?;
        let meta = file.metadata().map_err(|source| SealedError::Stat {
            item: SealedItem::Directory,
            path: path.clone(),
            source,
        })?;
        if !meta.is_dir() {
            return Err(SealedError::NotDirectory { path });
        }
        if meta.uid() != owner {
            return Err(SealedError::Owner {
                item: SealedItem::Directory,
                path,
                expected: owner,
                actual: meta.uid(),
            });
        }
        let mode = meta.mode() & 0o7777;
        if mode & 0o027 != 0 {
            return Err(SealedError::DirectoryExposed { path, mode });
        }
        Ok(Self { file, path, dev: meta.dev(), ino: meta.ino() })
    }

    /// The verified path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The retained descriptor.
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }

    /// Check that the path still names the retained inode (device and inode number).
    pub fn verify_identity(&self) -> Result<(), SealedError> {
        let meta = std::fs::symlink_metadata(&self.path).map_err(|source| SealedError::Stat {
            item: SealedItem::Directory,
            path: self.path.clone(),
            source,
        })?;
        if meta.dev() != self.dev || meta.ino() != self.ino {
            return Err(SealedError::IdentityChanged { path: self.path.clone() });
        }
        Ok(())
    }
}

/// The root must be absolute with only normal components.
fn check_root(root: &Path) -> Result<(), SealedError> {
    let mut components = root.components();
    if components.next() != Some(Component::RootDir) ||
        !components.all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(SealedError::PathNotCanonical { path: root.to_path_buf() });
    }
    Ok(())
}

/// The name must be relative with only normal components: its directories and its final name.
fn split_name(name: &Path) -> Result<(Vec<&std::ffi::OsStr>, &std::ffi::OsStr), SealedError> {
    let mut parts = Vec::new();
    for component in name.components() {
        match component {
            Component::Normal(part) => parts.push(part),
            _ => return Err(SealedError::PathNotCanonical { path: name.to_path_buf() }),
        }
    }
    let Some(file_name) = parts.pop() else {
        return Err(SealedError::PathNotCanonical { path: name.to_path_buf() });
    };
    Ok((parts, file_name))
}

fn c_name(bytes: &[u8], path: &Path) -> Result<CString, SealedError> {
    CString::new(bytes).map_err(|_| SealedError::PathNotCanonical { path: path.to_path_buf() })
}

fn open_error(item: SealedItem, path: PathBuf, source: io::Error) -> SealedError {
    match source.raw_os_error() {
        Some(libc::ELOOP) => SealedError::Symlink { item, path },
        Some(libc::ENOTDIR) if item == SealedItem::Directory => SealedError::NotDirectory { path },
        _ => SealedError::Open { item, path, source },
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, DirBuilder, OpenOptions},
        io::Write as _,
        os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _},
        process::Command,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;

    static NEXT: AtomicU64 = AtomicU64::new(0);
    const SECRET: &[u8] = b"0123456789abcdef-sealed";

    /// A unique `0700` directory of the current user: the declared root for development reads.
    struct Root(PathBuf);

    impl Root {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "openswarm-sealed-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn dir(&self, rel: &str, mode: u32) -> PathBuf {
            let p = self.0.join(rel);
            DirBuilder::new().mode(mode).create(&p).unwrap();
            // the umask masks the requested bits; fix the exact bits
            fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
            p
        }

        fn file(&self, rel: &str, mode: u32, bytes: &[u8]) -> PathBuf {
            let p = self.0.join(rel);
            let mut f =
                OpenOptions::new().write(true).create_new(true).mode(mode).open(&p).unwrap();
            f.write_all(bytes).unwrap();
            // create_new honours the umask; fix the exact bits
            fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
            p
        }

        fn reader(&self) -> SealedReader {
            SealedReader::development_current(self.path()).unwrap()
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn development_reads_its_own_0600_file_and_redacts_debug() {
        let root = Root::new();
        root.dir("a", 0o700);
        root.file("a/secret", 0o600, SECRET);
        let reader = root.reader();
        assert_eq!(reader.profile(), SealedProfile::Development);
        let secret = reader.read(Path::new("a/secret"), 64).unwrap();
        assert_eq!(secret.expose(), SECRET);
        assert_eq!(format!("{secret:?}"), "Secret(redacted)");
        assert!(!format!("{:?}", Some(&secret)).contains("0123"));
        assert_eq!(secret.len(), SECRET.len());
        // exactly max bytes is allowed; the reader does not add a minimum
        assert_eq!(reader.read(Path::new("a/secret"), SECRET.len()).unwrap().len(), SECRET.len());
    }

    #[test]
    fn symlinked_directory_component_is_refused() {
        let root = Root::new();
        root.dir("real", 0o700);
        root.file("real/secret", 0o600, SECRET);
        std::os::unix::fs::symlink(root.path().join("real"), root.path().join("link")).unwrap();
        let e = root.reader().read(Path::new("link/secret"), 64).unwrap_err();
        assert!(
            matches!(&e, SealedError::Symlink { item: SealedItem::Directory, path } if path.ends_with("link")),
            "{e}"
        );
    }

    #[test]
    fn symlinked_final_name_is_refused() {
        let root = Root::new();
        root.file("secret", 0o600, SECRET);
        std::os::unix::fs::symlink(root.path().join("secret"), root.path().join("alias")).unwrap();
        let e = root.reader().read(Path::new("alias"), 64).unwrap_err();
        assert!(
            matches!(&e, SealedError::Symlink { item: SealedItem::File, path } if path.ends_with("alias")),
            "{e}"
        );
    }

    #[test]
    fn fifo_is_refused_without_blocking() {
        let root = Root::new();
        let fifo = root.path().join("fifo");
        let status = Command::new("mkfifo").arg("-m").arg("600").arg(&fifo).status().unwrap();
        assert!(status.success());
        let e = root.reader().read(Path::new("fifo"), 64).unwrap_err();
        assert!(matches!(&e, SealedError::NotRegularFile { path } if path == &fifo), "{e}");
    }

    #[test]
    fn hard_link_is_refused() {
        let root = Root::new();
        root.file("secret", 0o600, SECRET);
        fs::hard_link(root.path().join("secret"), root.path().join("twin")).unwrap();
        let e = root.reader().read(Path::new("secret"), 64).unwrap_err();
        assert!(matches!(e, SealedError::Links { links: 2, .. }), "{e}");
    }

    #[test]
    fn wrong_group_is_refused_under_an_exact_group_policy() {
        let root = Root::new();
        let file = root.file("secret", 0o440, SECRET);
        let gid = fs::metadata(&file).unwrap().gid();
        let mut reader = root.reader();
        // the native group rule, applied to a file this test can create: expect a group it is not
        reader.policy.group = Some(gid ^ 1);
        reader.policy.mode = 0o440;
        let e = reader.read(Path::new("secret"), 64).unwrap_err();
        assert!(
            matches!(e, SealedError::Group { expected, actual, .. } if expected == gid ^ 1 && actual == gid),
            "{e}"
        );
        reader.policy.group = Some(gid);
        assert_eq!(reader.read(Path::new("secret"), 64).unwrap().expose(), SECRET);
    }

    #[test]
    fn wrong_mode_is_refused_exactly() {
        let root = Root::new();
        root.file("readable", 0o640, SECRET);
        root.file("sealed", 0o440, SECRET);
        let reader = root.reader();
        let e = reader.read(Path::new("readable"), 64).unwrap_err();
        assert!(matches!(e, SealedError::Mode { expected: 0o600, actual: 0o640, .. }), "{e}");
        // a native-shaped 0440 file is not a development secret
        let e = reader.read(Path::new("sealed"), 64).unwrap_err();
        assert!(matches!(e, SealedError::Mode { expected: 0o600, actual: 0o440, .. }), "{e}");
    }

    #[test]
    fn oversize_is_refused() {
        let root = Root::new();
        root.file("big", 0o600, &[b'x'; 65]);
        let e = root.reader().read(Path::new("big"), 64).unwrap_err();
        assert!(matches!(e, SealedError::TooLarge { max: 64, .. }), "{e}");
        assert_eq!(root.reader().read(Path::new("big"), 65).unwrap().len(), 65);
    }

    #[test]
    fn group_writable_ancestor_is_refused() {
        let root = Root::new();
        root.dir("shared", 0o770);
        root.file("shared/secret", 0o600, SECRET);
        let e = root.reader().read(Path::new("shared/secret"), 64).unwrap_err();
        assert!(
            matches!(&e, SealedError::AncestorWritable { path, mode: 0o770 } if path.ends_with("shared")),
            "{e}"
        );
        // the declared root itself is checked too
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o702)).unwrap();
        let e = root.reader().read(Path::new("shared/secret"), 64).unwrap_err();
        assert!(
            matches!(&e, SealedError::AncestorWritable { path, mode: 0o702 } if path == root.path()),
            "{e}"
        );
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn native_readers_refuse_a_user_owned_file_and_are_separate_from_development() {
        if sys::effective_uid() == 0 {
            eprintln!("skipped: running as root, a user-owned fixture cannot be made here");
            return;
        }
        let root = Root::new();
        root.file("secret", 0o440, SECRET);
        root.file("descriptor", 0o444, b"{}");
        // the native walk starts at `/` and refuses symbolic links, as macOS's `/var` is
        let canonical = fs::canonicalize(root.path()).unwrap();
        let secret = SealedReader::run_secret(&canonical, 1234).unwrap();
        assert_eq!(secret.profile(), SealedProfile::Native);
        let public = SealedReader::public_descriptor(&canonical).unwrap();
        assert_eq!(public.profile(), SealedProfile::Native);
        // the native walk starts at `/`; the first refusal is the first untrusted inode on the way,
        // whichever rule it breaks, and never the contents
        for (reader, name) in [(&secret, "secret"), (&public, "descriptor")] {
            let e = reader.read(Path::new(name), 64).unwrap_err();
            assert!(
                matches!(
                    e,
                    SealedError::Owner { expected: 0, .. } | SealedError::AncestorWritable { .. }
                ),
                "{e}"
            );
        }
        let e = TrustedDir::public_registry(&canonical).unwrap_err();
        assert!(
            matches!(
                e,
                SealedError::Owner { expected: 0, .. } | SealedError::AncestorWritable { .. }
            ),
            "{e}"
        );
    }

    #[test]
    fn public_registry_retains_the_root_owned_public_directory() {
        let directory = TrustedDir::public_registry(Path::new("/")).unwrap();
        directory.verify_identity().unwrap();
        assert_eq!(directory.path(), Path::new("/"));
    }

    #[test]
    fn trusted_dir_requires_root_ancestry_and_tracks_identity() {
        if sys::effective_uid() == 0 {
            eprintln!("skipped: running as root, a user-owned fixture cannot be made here");
            return;
        }
        let root = Root::new();
        let canonical = fs::canonicalize(root.path()).unwrap();
        let me = sys::effective_uid();
        // a user-owned component on the way is not root-owned: refused before the final directory
        let e = TrustedDir::native(&canonical.join("endpoints"), me).unwrap_err();
        assert!(
            matches!(
                e,
                SealedError::Owner { item: SealedItem::Directory, expected: 0, .. } |
                    SealedError::AncestorWritable { .. }
            ),
            "{e}"
        );
        assert!(matches!(
            TrustedDir::native(Path::new("/"), me),
            Err(SealedError::PathNotCanonical { .. })
        ));
        assert!(matches!(
            TrustedDir::native(Path::new("run/x"), me),
            Err(SealedError::PathNotCanonical { .. })
        ));
    }

    #[test]
    fn paths_must_be_canonical() {
        let root = Root::new();
        root.file("secret", 0o600, SECRET);
        let reader = root.reader();
        for bad in ["", ".", "..", "../secret", "a/../secret", "/secret"] {
            let e = reader.read(Path::new(bad), 64).unwrap_err();
            assert!(matches!(e, SealedError::PathNotCanonical { .. }), "{bad:?}: {e}");
        }
        assert!(matches!(
            SealedReader::development_current("relative/root"),
            Err(SealedError::PathNotCanonical { .. })
        ));
        assert!(matches!(
            SealedReader::run_secret("/a/../b", 1),
            Err(SealedError::PathNotCanonical { .. })
        ));
        let e = reader.read(Path::new("missing"), 64).unwrap_err();
        assert!(
            matches!(&e, SealedError::Open { item: SealedItem::File, source, .. } if source.kind() == io::ErrorKind::NotFound),
            "{e}"
        );
        let e = reader.read(Path::new("secret/x"), 64).unwrap_err();
        assert!(matches!(e, SealedError::NotDirectory { .. }), "{e}");
    }

    /// The native positive path needs root: a root-owned chain from `/` and a `root:<gid> 0440`
    /// file. Run on the Linux worker as root with `cargo test -p openswarm-service-auth --
    /// --ignored`.
    #[test]
    #[ignore = "native: requires Linux and root to create a root-owned 0440 chain under /run"]
    #[cfg(target_os = "linux")]
    fn native_reads_a_root_sealed_file() {
        assert_eq!(sys::effective_uid(), 0, "this native test must run as root");
        let dir = PathBuf::from(format!("/run/openswarm-sealed-{}", std::process::id()));
        DirBuilder::new().mode(0o755).create(&dir).unwrap();
        let file = dir.join("secret");
        fs::write(&file, SECRET).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o440)).unwrap();
        let gid = 65_534; // nogroup on Debian-family hosts; the registry fixes the real group
        std::os::unix::fs::lchown(&file, Some(0), Some(gid)).unwrap();
        let read = SealedReader::run_secret(&dir, gid).unwrap().read(Path::new("secret"), 64);
        let e = SealedReader::run_secret(&dir, gid ^ 1)
            .unwrap()
            .read(Path::new("secret"), 64)
            .unwrap_err();
        let service = dir.join("endpoints");
        DirBuilder::new().mode(0o750).create(&service).unwrap();
        fs::set_permissions(&service, fs::Permissions::from_mode(0o750)).unwrap();
        std::os::unix::fs::lchown(&service, Some(4242), Some(gid)).unwrap();
        let trusted = TrustedDir::native(&service, 4242);
        let wrong_owner = TrustedDir::native(&service, 4243).unwrap_err();
        let swapped = trusted.as_ref().ok().map(|t| {
            fs::rename(&service, dir.join("moved")).unwrap();
            DirBuilder::new().mode(0o750).create(&service).unwrap();
            t.verify_identity()
        });
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(read.unwrap().expose(), SECRET);
        assert!(matches!(e, SealedError::Group { .. }), "{e}");
        assert!(trusted.is_ok(), "{trusted:?}");
        assert!(matches!(wrong_owner, SealedError::Owner { expected: 4243, actual: 4242, .. }));
        assert!(matches!(swapped, Some(Err(SealedError::IdentityChanged { .. }))));
    }
}
