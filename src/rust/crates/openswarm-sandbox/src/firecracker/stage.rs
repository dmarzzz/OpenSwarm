//! Immutable artifacts into a jail without a copy: the kernel, the base drive and a world's drive
//! are bind-mounted read-only at their jail paths from a descriptor the provider verified.
//!
//! Each sealed source is hashed once, either by the helper before provider construction or by the
//! provider on first use. Later starts reopen it no-follow and compare
//! its full inode identity (device, inode, size, mode, owner, link count, mtime and ctime) with the
//! one recorded when it was hashed. An observed identity change forces a rehash, which must
//! reproduce the recorded digest (and a registered pin, for a world drive).
//!
//! The host kernel and root operator are trusted. Sealed sources must remain immutable for the
//! helper's lifetime; service and guest UIDs cannot write them. Metadata is change detection,
//! not cryptographic immutability: a privileged same-size write can retain the same timestamps
//! on filesystems whose clock resolution is coarser than their nanosecond fields. Such writes
//! violate the sealed-source contract. An unchanged identity therefore permits a start to read
//! none of the image's bytes, and N guests share one inode instead of N private copies.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
};

use crate::sys;

/// The jail names of everything [`bind`] mounts. Teardown detaches each before removing the jail.
pub(super) const MOUNTED: [&str; 3] = ["vmlinux", "rootfs.ext4", super::WORLD_DRIVE];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
    size: u64,
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Identity {
    fn of(m: &std::fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            size: m.len(),
            mode: m.mode(),
            uid: m.uid(),
            gid: m.gid(),
            nlink: m.nlink(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
        }
    }
}

#[derive(Debug, Clone)]
struct Seen {
    identity: Identity,
    sha256: String,
}

/// A digest verified against the bytes of a retained, owned regular-file descriptor.
///
/// Construction reads the complete file under the supplied bound and checks its identity before
/// and after hashing. The private descriptor and identity cannot be replaced or deserialized.
/// A native helper can transfer this proof to the provider after its mandatory verification,
/// avoiding a second read of those same sealed bytes. Final permissions must be applied first.
/// The trusted root owner must keep the source immutable through its use by the provider;
/// identical metadata cannot prove the absence of a privileged in-place write.
pub struct VerifiedArtifact {
    file: File,
    seen: Seen,
}

impl VerifiedArtifact {
    /// Verify from offset zero against the registered SHA-256 and maximum byte length. Refuse
    /// non-regular, foreign-owned, multiply linked or group/other-writable files, digest/length
    /// mismatches and identity changes during the read. This performs blocking filesystem I/O.
    pub fn verify(mut file: File, expected: &str, max_bytes: u64) -> Result<Self> {
        let identity = trusted_identity(&file)?;
        if identity.size > max_bytes {
            bail!("sealed source size differs from its bound");
        }
        file.rewind()?;
        let sha256 = hash(&file, identity, max_bytes)?;
        check_pin(identity.size, &sha256, Some((expected, max_bytes)))?;
        Ok(Self { file, seen: Seen { identity, sha256 } })
    }
}

fn trusted_identity(file: &File) -> Result<Identity> {
    let metadata = file.metadata()?;
    if !metadata.is_file() ||
        metadata.nlink() != 1 ||
        metadata.uid() != sys::euid() ||
        metadata.mode() & 0o022 != 0
    {
        bail!("untrusted sealed source");
    }
    Ok(Identity::of(&metadata))
}

fn check_pin(size: u64, sha256: &str, pin: Option<(&str, u64)>) -> Result<()> {
    if let Some((want, bound)) = pin {
        if size > bound {
            bail!("sealed source size differs from its bound");
        }
        if sha256 != want {
            bail!("sealed source differs from its registration");
        }
    }
    Ok(())
}

fn hash(file: &File, identity: Identity, bound: u64) -> Result<String> {
    let mut digest = Sha256::new();
    let n = std::io::copy(&mut file.take(bound.saturating_add(1)), &mut digest)?;
    if n > bound || n != identity.size {
        bail!("sealed source size differs from its bound or its inode");
    }
    if trusted_identity(file)? != identity {
        bail!("sealed source changed while it was hashed");
    }
    Ok(hex::encode(digest.finalize()))
}

fn open(src: &Path) -> Result<File> {
    Ok(std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(src)?)
}

/// A source the provider verified: the open descriptor to mount from and its digest.
pub(super) struct Verified {
    pub file: File,
    pub sha256: String,
    /// True when this call hashed the bytes (the first use, or a source that changed identity).
    pub hashed: bool,
}

/// What a provider learned about its sealed sources, keyed by path.
#[derive(Debug, Default)]
pub(super) struct Sealed {
    seen: Mutex<HashMap<PathBuf, Seen>>,
}

impl Sealed {
    /// Consume helper verification only if both its still-held descriptor and the reopened
    /// no-follow path have the verified identity. The first START uses the same identity check.
    pub fn retain(&self, src: &Path, verified: VerifiedArtifact) -> Result<()> {
        let file = open(src)?;
        let identity = trusted_identity(&file)?;
        if identity != verified.seen.identity ||
            trusted_identity(&verified.file)? != identity ||
            identity.mode & 0o444 != 0o444
        {
            bail!("sealed source changed after helper verification");
        }
        let mut seen = self.seen.lock().map_err(|_| anyhow::anyhow!("sealed cache poisoned"))?;
        if let Some(previous) = seen.get(src) &&
            previous.sha256 != verified.seen.sha256
        {
            bail!("sealed source changed since it was first verified");
        }
        seen.insert(src.into(), verified.seen);
        Ok(())
    }

    /// Open `src` no-follow and return it verified. A source must be a regular file owned by this
    /// process's user, with one link and no group or other write bit; one that others cannot read
    /// is made readable (`a+r`) before it is hashed, because the jailed VMM reads it under its own
    /// uid. `pin` is a registered `(sha256, max_bytes)` the bytes must match.
    pub fn verify(&self, src: &Path, pin: Option<(&str, u64)>) -> Result<Verified> {
        let file = open(src)?;
        let mut identity = trusted_identity(&file)?;
        if identity.mode & 0o444 != 0o444 {
            file.set_permissions(std::fs::Permissions::from_mode(
                (identity.mode | 0o444) & 0o7777,
            ))?;
            identity = trusted_identity(&file)?;
        }
        // The lock is held while hashing: a second start of the same source waits for the first
        // hash instead of repeating it.
        let mut seen = self.seen.lock().map_err(|_| anyhow::anyhow!("sealed cache poisoned"))?;
        if let Some(s) = seen.get(src) &&
            s.identity == identity
        {
            check_pin(identity.size, &s.sha256, pin)?;
            return Ok(Verified { file, sha256: s.sha256.clone(), hashed: false });
        }
        let bound = pin.map_or(u64::MAX, |(_, max)| max);
        let sha256 = hash(&file, identity, bound)?;
        check_pin(identity.size, &sha256, pin)?;
        if let Some(previous) = seen.get(src) &&
            previous.sha256 != sha256
        {
            bail!("sealed source changed since it was first verified");
        }
        seen.insert(src.into(), Seen { identity, sha256: sha256.clone() });
        Ok(Verified { file, sha256, hashed: true })
    }
}

/// Mount `source` read-only at `dst` (a new empty file in the jail) and read the mount back: the
/// jail path must be the verified inode, and read-only.
pub(super) fn bind(source: &Verified, dst: &Path) -> Result<()> {
    drop(
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o444)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dst)
            .with_context(|| format!("mount point {}", dst.display()))?,
    );
    sys::bind_readonly(&source.file, dst)
        .with_context(|| format!("bind mount onto {}", dst.display()))?;
    let want = source.file.metadata()?;
    let got = std::fs::symlink_metadata(dst)?;
    if (got.dev(), got.ino(), got.len()) != (want.dev(), want.ino(), want.len()) ||
        !sys::read_only(dst)?
    {
        let _detached = sys::detach(dst);
        bail!("bind mount readback differs from the verified source");
    }
    Ok(())
}

/// Detach every artifact mount under a jail root. Nothing mounted is not an error.
pub(super) fn unbind(root: &Path) -> Result<()> {
    for name in MOUNTED {
        let path = root.join(name);
        sys::detach(&path).with_context(|| format!("unmount {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl std::ops::Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _cleanup = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp(name: &str) -> TempDir {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("osw-stage-{name}-{}-{id}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => return TempDir(dir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create test directory: {error}"),
            }
        }
    }

    fn write(path: &Path, bytes: &[u8], mode: u32) {
        let _ = std::fs::remove_file(path);
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Exercise a detectable same-inode content change independently of filesystem clock
    /// resolution. Linux 6.8 can give a chmod/write/chmod sequence identical ctime and mtime;
    /// privileged writes without an identity change are outside the sealed-source contract.
    fn mutate_with_changed_identity(path: &Path) {
        let before = std::fs::metadata(path).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(path, b"other bytes").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444)).unwrap();
        File::open(path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(before.modified().unwrap() + std::time::Duration::from_secs(1)),
            )
            .unwrap();
        let after = std::fs::metadata(path).unwrap();
        assert_eq!(
            (before.dev(), before.ino(), before.len()),
            (after.dev(), after.ino(), after.len())
        );
        assert_ne!(before.modified().unwrap(), after.modified().unwrap());
    }

    /// The first verification hashes; an unchanged inode is not read again; a rewrite (new ctime)
    /// is rehashed and refused when its bytes changed.
    #[test]
    fn hashes_once_and_refuses_a_changed_source() {
        let dir = temp("once");
        let src = dir.join("rootfs.ext4");
        write(&src, b"image bytes", 0o400);
        let sealed = Sealed::default();
        let first = sealed.verify(&src, None).unwrap();
        assert!(first.hashed);
        assert_eq!(first.sha256, hex::encode(Sha256::digest(b"image bytes")));
        // made readable for the jailed VMM, and that chmod is part of the recorded identity
        assert_eq!(std::fs::metadata(&src).unwrap().mode() & 0o777, 0o444);
        let again = sealed.verify(&src, None).unwrap();
        assert!(!again.hashed);
        assert_eq!(again.sha256, first.sha256);
        write(&src, b"other bytes", 0o444);
        let error = sealed.verify(&src, None).err().unwrap().to_string();
        assert!(error.contains("changed since it was first verified"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A registered pin is checked on the hash; the size bound too.
    #[test]
    fn a_pin_and_its_bound_are_enforced() {
        let dir = temp("pin");
        let src = dir.join("world.drive");
        write(&src, b"drive", 0o444);
        let sha = hex::encode(Sha256::digest(b"drive"));
        let sealed = Sealed::default();
        assert!(sealed.verify(&src, Some((&sha, 5))).unwrap().hashed);
        let wrong = Sealed::default().verify(&src, Some(("00", 5))).err().unwrap().to_string();
        assert!(wrong.contains("differs from its registration"), "{wrong}");
        let big = Sealed::default().verify(&src, Some((&sha, 4))).err().unwrap().to_string();
        assert!(big.contains("bound"), "{big}");
        // A cache hit still must honor the current caller's registration and bound.
        let wrong = sealed.verify(&src, Some(("00", 5))).err().unwrap().to_string();
        assert!(wrong.contains("differs from its registration"), "{wrong}");
        let big = sealed.verify(&src, Some((&sha, 4))).err().unwrap().to_string();
        assert!(big.contains("bound"), "{big}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn helper_verification_is_reused_on_the_first_start() {
        let dir = temp("handoff");
        let src = dir.join("rootfs.ext4");
        write(&src, b"image bytes", 0o444);
        let sha = hex::encode(Sha256::digest(b"image bytes"));
        let mut file = open(&src).unwrap();
        // A verifier must start from zero even when handed the helper's just-written descriptor.
        file.seek(std::io::SeekFrom::End(0)).unwrap();
        let verified = VerifiedArtifact::verify(file, &sha, 11).unwrap();
        let sealed = Sealed::default();
        sealed.retain(&src, verified).unwrap();
        let mut first = sealed.verify(&src, Some((&sha, 11))).unwrap();
        assert!(!first.hashed);
        assert_eq!(first.sha256, sha);
        assert_eq!(first.file.stream_position().unwrap(), 0);
        assert_eq!(first.file.metadata().unwrap().ino(), std::fs::metadata(&src).unwrap().ino());
        let wrong = sealed.verify(&src, Some(("wrong", 11))).err().unwrap().to_string();
        assert!(wrong.contains("differs from its registration"), "{wrong}");
        let big = sealed.verify(&src, Some((&sha, 10))).err().unwrap().to_string();
        assert!(big.contains("bound"), "{big}");
    }

    #[test]
    fn helper_proof_requires_matching_bytes_and_bound() {
        let dir = temp("proof");
        let src = dir.join("rootfs.ext4");
        write(&src, b"image bytes", 0o444);
        let sha = hex::encode(Sha256::digest(b"image bytes"));
        let wrong =
            VerifiedArtifact::verify(open(&src).unwrap(), "wrong", 11).err().unwrap().to_string();
        assert!(wrong.contains("differs from its registration"), "{wrong}");
        let big =
            VerifiedArtifact::verify(open(&src).unwrap(), &sha, 10).err().unwrap().to_string();
        assert!(big.contains("bound"), "{big}");
    }

    #[test]
    fn stale_helper_proofs_are_refused_before_handoff() {
        let dir = temp("stale-proof");
        let src = dir.join("rootfs.ext4");
        let sha = hex::encode(Sha256::digest(b"image bytes"));
        for change in ["replace", "write", "mode", "hardlink", "symlink"] {
            write(&src, b"image bytes", 0o444);
            let proof = VerifiedArtifact::verify(open(&src).unwrap(), &sha, 11).unwrap();
            match change {
                "replace" => write(&src, b"image bytes", 0o444),
                "write" => mutate_with_changed_identity(&src),
                "mode" => {
                    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o400)).unwrap()
                }
                "hardlink" => std::fs::hard_link(&src, dir.join("alias")).unwrap(),
                "symlink" => {
                    std::fs::remove_file(&src).unwrap();
                    std::os::unix::fs::symlink(dir.join("alias"), &src).unwrap();
                }
                _ => unreachable!(),
            }
            assert!(Sealed::default().retain(&src, proof).is_err(), "{change}");
        }
    }

    #[test]
    fn handed_off_sources_are_revalidated_after_replacement_or_identity_change() {
        let dir = temp("handoff-mutation");
        let src = dir.join("rootfs.ext4");
        write(&src, b"image bytes", 0o444);
        let sha = hex::encode(Sha256::digest(b"image bytes"));
        let proof = VerifiedArtifact::verify(open(&src).unwrap(), &sha, 11).unwrap();
        let sealed = Sealed::default();
        sealed.retain(&src, proof).unwrap();
        // Replacement with identical bytes is allowed only after a fresh complete hash.
        let replacement = dir.join("replacement");
        write(&replacement, b"image bytes", 0o444);
        std::fs::rename(&replacement, &src).unwrap();
        assert!(sealed.verify(&src, Some((&sha, 11))).unwrap().hashed);
        // A detectable mutation of that same inode must not inherit previous verification.
        mutate_with_changed_identity(&src);
        let error = sealed.verify(&src, None).err().unwrap().to_string();
        assert!(error.contains("changed since it was first verified"), "{error}");
    }

    /// Group or other writable, hard-linked and symlinked sources are refused.
    #[test]
    fn untrusted_sources_are_refused() {
        let dir = temp("untrusted");
        let src = dir.join("vmlinux");
        write(&src, b"k", 0o666);
        assert!(Sealed::default().verify(&src, None).is_err());
        write(&src, b"k", 0o444);
        std::fs::hard_link(&src, dir.join("second")).unwrap();
        assert!(Sealed::default().verify(&src, None).is_err());
        std::fs::remove_file(dir.join("second")).unwrap();
        std::os::unix::fs::symlink(&src, dir.join("link")).unwrap();
        assert!(Sealed::default().verify(&dir.join("link"), None).is_err());
        assert!(Sealed::default().verify(&src, None).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
