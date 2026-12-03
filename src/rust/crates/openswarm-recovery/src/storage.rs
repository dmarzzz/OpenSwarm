//! Descriptor-held private storage. Paths are used only to admit the directory.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    os::{fd::OwnedFd, unix::fs::MetadataExt},
    path::Path,
};

use rustix::fs::{AtFlags, Dir, FlockOperation, Mode, OFlags, RenameFlags};

use crate::{Error, Limits};

pub(crate) const INPUTS: &str = "replica-inputs.jsonl";
pub(crate) const EVENTS: &str = "replica-events.jsonl";
pub(crate) const PENDING: &str = ".checkpoint.pending";
pub(crate) const CONFIG: &str = "config.json";
pub(crate) const IDENTITY: &str = "identity.json";
pub(crate) const READY: &str = "ready.json";
const LOCK: &str = ".replica.lock";

fn io(operation: &'static str, source: std::io::Error) -> Error {
    Error::Durability { operation, source }
}
fn os(operation: &'static str, source: rustix::io::Errno) -> Error {
    io(operation, source.into())
}

/// Held until the replica is dropped. Every subsequent open/rename/unlink uses this descriptor.
pub(crate) struct Storage {
    dir: OwnedFd,
    _lock: File,
    limits: Limits,
}
impl Storage {
    pub(crate) fn create(path: &Path, limits: Limits) -> Result<Self, Error> {
        let name = path.file_name().ok_or(Error::Storage)?;
        let parent = openswarm_record::publish::open_dir(path.parent().ok_or(Error::Storage)?)
            .map_err(|_| Error::Storage)?;
        rustix::fs::mkdirat(&parent, name, Mode::from_raw_mode(0o700))
            .map_err(|e| os("create directory", e))?;
        let dir = rustix::fs::openat(
            &parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| Error::Storage)?;
        rustix::fs::fchmod(&dir, Mode::from_raw_mode(0o700))
            .map_err(|e| os("set directory mode", e))?;
        let store = Self::admit(dir, limits, true)?;
        rustix::fs::fsync(&parent).map_err(|e| os("sync parent", e))?;
        Ok(store)
    }
    pub(crate) fn open(path: &Path, limits: Limits) -> Result<Self, Error> {
        let dir = openswarm_record::publish::open_dir(path).map_err(|_| Error::Storage)?;
        Self::admit(dir, limits, false)
    }
    fn admit(dir: OwnedFd, limits: Limits, create: bool) -> Result<Self, Error> {
        Self::directory(&dir)?;
        let mut flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        if create {
            flags |= OFlags::CREATE | OFlags::EXCL;
        }
        let fd = rustix::fs::openat(&dir, LOCK, flags, Mode::from_raw_mode(0o600))
            .map_err(|_| Error::Storage)?;
        let lock = File::from(fd);
        Self::metadata(&lock, 0)?;
        if create {
            lock.sync_all().map_err(|e| io("sync lock", e))?;
        }
        rustix::fs::flock(&lock, FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| Error::Storage)?;
        Ok(Self { dir, _lock: lock, limits })
    }
    fn directory(dir: &OwnedFd) -> Result<(), Error> {
        let m = rustix::fs::fstat(dir).map_err(|_| Error::Storage)?;
        if m.st_uid != rustix::process::geteuid().as_raw() || m.st_mode & 0o7777 != 0o700 {
            return Err(Error::Storage);
        }
        Ok(())
    }
    fn metadata(file: &File, max: u64) -> Result<std::fs::Metadata, Error> {
        let m = file.metadata().map_err(|_| Error::Storage)?;
        if !m.is_file() ||
            m.uid() != rustix::process::geteuid().as_raw() ||
            m.mode() & 0o7777 != 0o600 ||
            m.nlink() != 1
        {
            return Err(Error::Storage);
        }
        if m.len() > max {
            return Err(Error::Bounds);
        }
        Ok(m)
    }
    fn file(&self, name: &str, write: bool) -> Result<File, Error> {
        Self::directory(&self.dir)?;
        let flags = if write { OFlags::RDWR } else { OFlags::RDONLY };
        let fd = rustix::fs::openat(
            &self.dir,
            name,
            flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| Error::Storage)?;
        let f = File::from(fd);
        Self::metadata(&f, self.limits.disk_bytes)?;
        Ok(f)
    }
    pub(crate) fn entries(&self) -> Result<Vec<(String, u64)>, Error> {
        Self::directory(&self.dir)?;
        let mut entries = Vec::new();
        let dir = Dir::read_from(&self.dir).map_err(|_| Error::Storage)?;
        let mut total = 0_u64;
        for entry in dir {
            let entry = entry.map_err(|_| Error::Storage)?;
            let raw = entry.file_name().to_bytes();
            if matches!(raw, b"." | b"..") {
                continue;
            }
            if entries.len() as u64 >= self.limits.checkpoints + 7 {
                return Err(Error::Bounds);
            }
            let name = std::str::from_utf8(raw).map_err(|_| Error::Storage)?.to_owned();
            let f = self.file(&name, false)?;
            let size = Self::metadata(&f, self.limits.disk_bytes)?.len();
            total = total
                .checked_add(size)
                .filter(|v| *v <= self.limits.disk_bytes)
                .ok_or(Error::Bounds)?;
            entries.push((name, size));
        }
        entries.sort();
        Ok(entries)
    }
    fn grow(&self, bytes: u64) -> Result<(), Error> {
        let total = self
            .entries()?
            .iter()
            .try_fold(0_u64, |sum, (_, n)| sum.checked_add(*n).ok_or(Error::Bounds))?;
        total.checked_add(bytes).filter(|v| *v <= self.limits.disk_bytes).ok_or(Error::Bounds)?;
        Ok(())
    }
    pub(crate) fn read(&self, name: &str, max: u64) -> Result<Vec<u8>, Error> {
        let mut f = self.file(name, false)?;
        let before = Self::metadata(&f, max)?;
        let mut raw = Vec::new();
        (&mut f).take(max + 1).read_to_end(&mut raw).map_err(|e| io("read", e))?;
        let after = Self::metadata(&f, max)?;
        if before.len() != raw.len() as u64 ||
            before.len() != after.len() ||
            before.mtime() != after.mtime() ||
            before.mtime_nsec() != after.mtime_nsec()
        {
            return Err(Error::Storage);
        }
        Ok(raw)
    }
    pub(crate) fn create_file(&self, name: &str, raw: &[u8]) -> Result<(), Error> {
        self.grow(raw.len() as u64)?;
        let fd = rustix::fs::openat(
            &self.dir,
            name,
            OFlags::WRONLY |
                OFlags::CREATE |
                OFlags::EXCL |
                OFlags::NOFOLLOW |
                OFlags::NONBLOCK |
                OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|e| os("create file", e))?;
        let mut f = File::from(fd);
        Self::metadata(&f, 0)?;
        f.write_all(raw).map_err(|e| io("write file", e))?;
        f.sync_all().map_err(|e| io("sync file", e))
    }
    pub(crate) fn append(&self, name: &str, offset: u64, raw: &[u8]) -> Result<(), Error> {
        self.grow(raw.len() as u64)?;
        let mut f = self.file(name, true)?;
        if Self::metadata(&f, self.limits.disk_bytes)?.len() != offset {
            return Err(Error::Storage);
        }
        f.seek(SeekFrom::End(0)).map_err(|e| io("seek append", e))?;
        f.write_all(raw).map_err(|e| io("append", e))
    }
    pub(crate) fn sync_file(&self, name: &str) -> Result<(), Error> {
        self.file(name, true)?.sync_all().map_err(|e| io("sync stream", e))
    }
    pub(crate) fn truncate(&self, name: &str, len: u64) -> Result<(), Error> {
        let f = self.file(name, true)?;
        if f.metadata().map_err(|_| Error::Storage)?.len() < len {
            return Err(Error::Storage);
        }
        f.set_len(len).map_err(|e| io("truncate tail", e))?;
        f.sync_all().map_err(|e| io("sync truncated stream", e))
    }
    pub(crate) fn remove_pending(&self) -> Result<(), Error> {
        let _f = self.file(PENDING, false)?;
        rustix::fs::unlinkat(&self.dir, PENDING, AtFlags::empty())
            .map_err(|e| os("remove pending", e))
    }
    pub(crate) fn rename_pending(&self, name: &str) -> Result<(), Error> {
        let _f = self.file(PENDING, false)?;
        rustix::fs::renameat_with(&self.dir, PENDING, &self.dir, name, RenameFlags::NOREPLACE)
            .map_err(|e| os("publish checkpoint", e))
    }
    pub(crate) fn sync_dir(&self) -> Result<(), Error> {
        rustix::fs::fsync(&self.dir).map_err(|e| os("sync directory", e))
    }
    pub(crate) fn fixed(name: &str) -> bool {
        matches!(name, INPUTS | EVENTS | CONFIG | IDENTITY | READY | LOCK | PENDING)
    }
}
