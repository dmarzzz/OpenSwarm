//! Descriptor-based root filesystem operations. Paths enter only from root config.
#![allow(unsafe_code)]

use std::{
    ffi::CString,
    fs::File,
    io::{Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    },
    path::{Path, PathBuf},
};

use crate::startup::factory::{complete_operation, Artifact as FactoryArtifact, Operation};
use anyhow::{bail, Context, Result};
use openswarm_sandbox::firecracker::VerifiedArtifact;

pub(crate) struct Directory {
    file: File,
    path: PathBuf,
}

fn c_name(name: &str) -> Result<CString> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        bail!("invalid registered filename");
    }
    CString::new(name).context("filename contains NUL")
}

fn open_at(dir: i32, name: &CString, flags: i32, mode: u32) -> Result<File> {
    // SAFETY: the NUL-terminated name lives through the call; returned fd has one owner.
    let fd = unsafe {
        libc::openat(dir, name.as_ptr(), flags | libc::O_CLOEXEC | libc::O_NOFOLLOW, mode)
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: openat returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
const DIR_FLAGS: i32 = libc::O_PATH | libc::O_DIRECTORY;
#[cfg(not(target_os = "linux"))]
const DIR_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY;

impl Directory {
    pub(crate) fn root(path: &Path) -> Result<Self> {
        Self::trusted(path, None)
    }

    /// Only the final socket directory may belong to its registered service UID.
    pub(crate) fn trusted(path: &Path, final_owner: Option<u32>) -> Result<Self> {
        Self::walk(path, final_owner, true)
    }

    /// Search-only directory proof for unprivileged clients: no listing permission required.
    pub(crate) fn search(path: &Path) -> Result<Self> {
        Self::walk(path, None, false)
    }

    fn walk(path: &Path, final_owner: Option<u32>, readable: bool) -> Result<Self> {
        let text = path.to_str().context("non-UTF8 registered path")?;
        if !text.starts_with('/') ||
            (text != "/" && text[1..].split('/').any(|s| s.is_empty() || s == "." || s == ".."))
        {
            bail!("registered path must be absolute and canonical");
        }
        let mut file = File::open("/")?;
        let parts: Vec<&str> = text[1..].split('/').filter(|s| !s.is_empty()).collect();
        for (index, part) in parts.iter().enumerate() {
            let next = open_at(file.as_raw_fd(), &c_name(part)?, DIR_FLAGS, 0)?;
            let metadata = next.metadata()?;
            let owner = if index + 1 == parts.len() { final_owner.unwrap_or(0) } else { 0 };
            if metadata.uid() != owner || !metadata.is_dir() || metadata.mode() & 0o022 != 0 {
                bail!("untrusted registered directory");
            }
            file = next;
        }
        // O_PATH cannot fsync; open the same inode through its retained fd.
        let file = if readable {
            open_at(
                file.as_raw_fd(),
                &CString::new(".").expect("literal"),
                libc::O_RDONLY | libc::O_DIRECTORY,
                0,
            )?
        } else {
            file
        };
        Ok(Self { file, path: path.to_path_buf() })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn child(&self, name: &str, mode: u32, group: u32) -> Result<Self> {
        let name_c = c_name(name)?;
        // SAFETY: valid directory fd and NUL-terminated child name.
        let result =
            unsafe { libc::mkdirat(self.file.as_raw_fd(), name_c.as_ptr(), mode as libc::mode_t) };
        if result != 0 &&
            std::io::Error::last_os_error().kind() != std::io::ErrorKind::AlreadyExists
        {
            return Err(std::io::Error::last_os_error().into());
        }
        let child = open_at(self.file.as_raw_fd(), &name_c, libc::O_RDONLY | libc::O_DIRECTORY, 0)?;
        let metadata = child.metadata()?;
        if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
            bail!("untrusted child directory");
        }
        // SAFETY: descriptor is an opened root-owned directory; uid remains root.
        if unsafe { libc::fchown(child.as_raw_fd(), 0, group) } != 0 ||
            unsafe { libc::fchmod(child.as_raw_fd(), mode as libc::mode_t) } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        self.file.sync_all()?;
        Ok(Self { file: child, path: self.path.join(name) })
    }

    pub(crate) fn read_file(&self, name: &str, cap: u64) -> Result<File> {
        self.read_file_with_len(name, cap).map(|(file, _)| file)
    }

    /// Reuse the length from the mandatory check; optional diagnostics need no extra stat.
    pub(crate) fn read_file_with_len(&self, name: &str, cap: u64) -> Result<(File, u64)> {
        let file =
            open_at(self.file.as_raw_fd(), &c_name(name)?, libc::O_RDONLY | libc::O_NONBLOCK, 0)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() ||
            metadata.uid() != 0 ||
            metadata.nlink() != 1 ||
            metadata.mode() & 0o022 != 0 ||
            metadata.len() > cap
        {
            bail!("registered file failed type, owner, link, permission or length check");
        }
        Ok((file, metadata.len()))
    }

    pub(crate) fn read_json<T: serde::de::DeserializeOwned>(
        &self,
        name: &str,
        cap: usize,
    ) -> Result<T> {
        let file = self.read_file(name, cap as u64)?;
        let mut bytes = Vec::with_capacity((file.metadata()?.len() as usize).min(cap));
        file.take(cap as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > cap {
            bail!("registered JSON exceeds its byte limit");
        }
        serde_json::from_slice(&bytes).context("invalid registered JSON")
    }

    pub(crate) fn lock(&self) -> Result<File> {
        let file = open_at(
            self.file.as_raw_fd(),
            &c_name("helper.lock")?,
            libc::O_RDWR | libc::O_CREAT | libc::O_NONBLOCK,
            0o600,
        )?;
        let metadata = file.metadata()?;
        if !metadata.is_file() ||
            metadata.uid() != 0 ||
            metadata.nlink() != 1 ||
            metadata.mode() & 0o077 != 0
        {
            bail!("unsafe helper lock");
        }
        file.try_lock().context("a helper already owns this registered run")?;
        Ok(file)
    }

    /// Publish a new immutable regular file without replacing an existing receipt. The bytes are
    /// staged in this directory itself; use [`Self::publish_from`] when readers enumerate the
    /// published directory and must never see a temporary name.
    pub(crate) fn publish(&self, name: &str, bytes: &[u8], group: u32) -> Result<()> {
        self.publish_from(self, name, bytes, group)
    }

    /// Publish a new immutable regular file into `self`, staging it in `staging` (a root-only
    /// directory on the same filesystem). The Witness enumerates `receipts/` and refuses every
    /// foreign name, so a temporary file must never appear there: it is written, owned, moded and
    /// fsynced under `staging`, then moved with `renameat2(RENAME_NOREPLACE)`, which is atomic and
    /// never replaces prior evidence; both directories are fsynced afterwards.
    pub(crate) fn publish_from(
        &self,
        staging: &Self,
        name: &str,
        bytes: &[u8],
        group: u32,
    ) -> Result<()> {
        let final_name = c_name(name)?;
        let temp_name = c_name(&format!(".tmp-{}", hex::encode(rand::random::<[u8; 16]>())))?;
        let mut file = open_at(
            staging.file.as_raw_fd(),
            &temp_name,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )?;
        file.write_all(bytes)?;
        // SAFETY: new private file descriptor, no other writer can access it.
        if unsafe { libc::fchown(file.as_raw_fd(), 0, group) } != 0 ||
            unsafe { libc::fchmod(file.as_raw_fd(), 0o440) } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        file.sync_all()?;
        #[cfg(target_os = "linux")]
        {
            // SAFETY: both names and directory descriptors remain valid; no-replace preserves prior
            // evidence.
            let result = unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    staging.file.as_raw_fd(),
                    temp_name.as_ptr(),
                    self.file.as_raw_fd(),
                    final_name.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            if result != 0 {
                let err = std::io::Error::last_os_error();
                // SAFETY: the staged name is ours alone; removing it leaves no partial publication.
                unsafe { libc::unlinkat(staging.file.as_raw_fd(), temp_name.as_ptr(), 0) };
                return Err(err.into());
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = final_name;
            bail!("native lifecycle publication requires Linux renameat2");
        }
        #[cfg(target_os = "linux")]
        {
            staging.file.sync_all()?;
            self.file.sync_all()?;
            Ok(())
        }
    }

    /// Write `bytes` to a new temporary file in this directory, owned `root:group` and mode 0440,
    /// without making it durable or visible under `name`: the first half of a batched
    /// publication ([`Staged::sync`], [`Self::publish_staged`], [`Self::sync`]).
    pub(crate) fn stage(&self, name: &str, bytes: &[u8], group: u32) -> Result<Staged> {
        let name = c_name(name)?;
        let temp = c_name(&format!(".tmp-{}", hex::encode(rand::random::<[u8; 16]>())))?;
        let mut file = open_at(
            self.file.as_raw_fd(),
            &temp,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )?;
        file.write_all(bytes)?;
        // SAFETY: new private file descriptor, no other writer can access it.
        if unsafe { libc::fchown(file.as_raw_fd(), 0, group) } != 0 ||
            unsafe { libc::fchmod(file.as_raw_fd(), 0o440) } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Staged { temp, name, file })
    }

    /// Move a file [`Self::stage`]d in `staging` into this directory under its name with
    /// `renameat2(RENAME_NOREPLACE)`: atomic, and never replacing prior evidence. Durable once
    /// both directories are [`Self::sync`]ed.
    pub(crate) fn publish_staged(&self, staging: &Self, staged: &Staged) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: both names and directory descriptors remain valid; no-replace preserves
            // prior evidence.
            let result = unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    staging.file.as_raw_fd(),
                    staged.temp.as_ptr(),
                    self.file.as_raw_fd(),
                    staged.name.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            if result != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (staging, staged);
            bail!("native lifecycle publication requires Linux renameat2");
        }
    }

    /// fsync this directory: the names created or moved in it are durable when this returns.
    pub(crate) fn sync(&self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }

    /// Copy from an already checked descriptor; never hardlink a pinned input. Return the
    /// verification proof for the same final-permission descriptor so START need not rehash it.
    pub(crate) fn copy_verified(
        &self,
        name: &str,
        mut source: File,
        expected: &str,
        cap: u64,
        executable: bool,
        progress: &mut FactoryArtifact<'_>,
    ) -> Result<(PathBuf, VerifiedArtifact)> {
        let name_c = c_name(name)?;
        let mut target = open_at(
            self.file.as_raw_fd(),
            &name_c,
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
            0o600,
        )?;
        let timing = progress.operation(Operation::Copy);
        let copied = std::io::copy(&mut (&mut source).take(cap.saturating_add(1)), &mut target)?;
        if copied > cap {
            bail!("artifact grew past its byte limit");
        }
        complete_operation(timing);
        progress.bytes(copied);
        let timing = progress.operation(Operation::SyncBeforeMode);
        target.sync_all()?;
        complete_operation(timing);
        let timing = progress.operation(Operation::SetMode);
        // SAFETY: own new root file in a root-only directory. No caller receives its path until
        // the subsequent verification succeeds. Images need final guest-readable permissions
        // before verification captures their inode identity.
        if unsafe { libc::fchmod(target.as_raw_fd(), if executable { 0o500 } else { 0o444 }) } != 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        complete_operation(timing);
        let timing = progress.operation(Operation::SyncAfterMode);
        target.sync_all()?;
        complete_operation(timing);
        let timing = progress.operation(Operation::Verify);
        let verified = VerifiedArtifact::verify(target, expected, cap)?;
        complete_operation(timing);
        let timing = progress.operation(Operation::DirectorySync);
        self.file.sync_all()?;
        complete_operation(timing);
        Ok((self.path.join(name), verified))
    }
}

/// A file written under a temporary name by [`Directory::stage`], awaiting publication.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct Staged {
    temp: CString,
    name: CString,
    file: File,
}

impl Staged {
    /// fsync this file's bytes and inode (only this file: never the filesystem's other writers).
    pub(crate) fn sync(&self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }
}

pub(crate) fn root_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    #[ignore = "Linux root only, dedicated worker namespace and no guests"]
    fn native_descriptor_and_immutable_publication_guards() {
        assert_eq!(root_uid(), 0);
        let base =
            std::env::var_os("OPENSWARM_NATIVE_TEST_ROOT").expect("explicit dedicated test root");
        let root = Directory::root(Path::new(&base)).unwrap();
        let test = root
            .child(&format!("fs-{}", hex::encode(rand::random::<[u8; 8]>())), 0o700, 0)
            .unwrap();
        let staging = root
            .child(&format!("staging-{}", hex::encode(rand::random::<[u8; 8]>())), 0o700, 0)
            .unwrap();
        test.publish_from(&staging, "receipt", b"sealed", 31003).unwrap();
        // The published directory never holds a temporary name, and the staging directory is empty
        // again: enumerating readers (the Witness) see only receipts.
        for dir in [test.path(), staging.path()] {
            for entry in std::fs::read_dir(dir).unwrap() {
                let name = entry.unwrap().file_name();
                assert!(!name.to_string_lossy().starts_with(".tmp-"), "{name:?} in {dir:?}");
            }
        }
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
        let file = test.read_file("receipt", 6).unwrap();
        let meta = file.metadata().unwrap();
        assert_eq!(
            (meta.uid(), meta.gid(), meta.nlink(), meta.mode() & 0o777),
            (0, 31003, 1, 0o440)
        );
        assert!(test.publish_from(&staging, "receipt", b"replacement", 31003).is_err());
        assert_eq!(
            std::fs::read_dir(staging.path()).unwrap().count(),
            0,
            "a refused publication leaves no temp"
        );
        assert!(test.read_file("receipt", 5).is_err());
        std::os::unix::fs::symlink("receipt", test.path().join("symlink")).unwrap();
        assert!(test.read_file("symlink", 100).is_err());
        std::fs::hard_link(test.path().join("receipt"), test.path().join("alias")).unwrap();
        assert!(test.read_file("receipt", 100).is_err());
        std::fs::remove_file(test.path().join("alias")).unwrap();
        let expected = hex::encode(Sha256::digest(b"sealed"));
        test.copy_verified(
            "copy",
            test.read_file("receipt", 6).unwrap(),
            &expected,
            6,
            false,
            &mut FactoryArtifact::new(
                None,
                crate::startup::factory::Class::Rootfs,
                crate::startup::factory::Mode::Fresh,
            ),
        )
        .unwrap();
        assert_eq!(test.read_file("receipt", 6).unwrap().metadata().unwrap().nlink(), 1);
        assert_eq!(test.read_file("copy", 6).unwrap().metadata().unwrap().nlink(), 1);
        // Concurrent lister: the Witness enumerates receipts/ and refuses any name that is not
        // `event-%012d.json`. With in-place staging a reader could observe `.tmp-<hex>` between its
        // O_EXCL creation and the rename; staging in the sibling must make that unobservable while
        // a stream of publications is in flight. A post-return check alone would also pass
        // the old code.
        let published = root
            .child(&format!("stream-{}", hex::encode(rand::random::<[u8; 8]>())), 0o750, 31003)
            .unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lister = {
            let dir = published.path().to_path_buf();
            let stop = std::sync::Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut foreign = Vec::new();
                let mut scans = 0u64;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    for entry in std::fs::read_dir(&dir).unwrap() {
                        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
                        let ok = name.len() == "event-000000000000.json".len() &&
                            name.starts_with("event-") &&
                            name.ends_with(".json") &&
                            name[6..18].bytes().all(|b| b.is_ascii_digit());
                        if !ok {
                            foreign.push(name);
                        }
                    }
                    scans += 1;
                }
                (foreign, scans)
            })
        };
        for sequence in 0..400u64 {
            published
                .publish_from(&staging, &format!("event-{sequence:012}.json"), b"{}", 31003)
                .unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        let (foreign, scans) = lister.join().unwrap();
        assert!(scans > 0, "the lister never ran");
        assert!(foreign.is_empty(), "a concurrent lister observed foreign names: {foreign:?}");
        assert_eq!(std::fs::read_dir(published.path()).unwrap().count(), 400);
        assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
        std::fs::remove_dir_all(published.path()).unwrap();
        std::fs::remove_dir_all(staging.path()).unwrap();
        let writable = test.child("writable", 0o700, 0).unwrap();
        std::fs::set_permissions(writable.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(Directory::root(writable.path()).is_err());
        let bad = test.path().join("ancestor-link");
        std::os::unix::fs::symlink(writable.path(), &bad).unwrap();
        assert!(Directory::root(&bad).is_err());
        std::fs::remove_dir_all(test.path()).unwrap();
    }
}
