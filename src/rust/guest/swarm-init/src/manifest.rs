//! The launch manifest (`docs/GUEST-IMAGE.md` §3, `docs/RUST_GUEST.md` §2):
//! `/etc/openswarm/launches.json`, root-owned data in the immutable image that pins the executables
//! init may exec. Parsed and checked here; the Linux part opens a row's file once, checks it on the
//! descriptor, hashes that descriptor and keeps it for `execveat`.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const PATH: &str = "/etc/openswarm/launches.json";
/// The manifest file at most.
pub const MAX_BYTES: usize = 64 * 1024;
/// Where a row's executable may live: under these directories (no `.`/`..`), …
pub const ROOTS: &[&str] = &["/usr/local/bin/", "/usr/bin/", "/usr/sbin/"];
/// … or exactly one of these (the world-host interpreter of the world image, `docs/GUEST-IMAGE.md`
/// §3).
pub const EXACT: &[&str] = &["/opt/python/bin/python3.12"];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub v: u32,
    pub arch: String,
    pub rows: BTreeMap<String, Row>,
}

/// The arch this init was built for, as the manifest names it.
pub const ARCH: &str = std::env::consts::ARCH;

fn hex_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

impl Manifest {
    /// Parse and check: version 1, this arch, plain row ids, absolute resolved paths under
    /// [`ROOTS`], lowercase hex digests, at least the `swarm` row (every image has `swarm`;
    /// `nanocodex` may be absent on aarch64).
    pub fn parse(bytes: &[u8]) -> Result<Manifest, String> {
        if bytes.len() > MAX_BYTES {
            return Err(format!("manifest of {} bytes is over {MAX_BYTES}", bytes.len()));
        }
        openswarm_proto::strict::object_keys(bytes).map_err(|e| format!("manifest: {e}"))?;
        let m: Manifest = serde_json::from_slice(bytes).map_err(|e| format!("manifest: {e}"))?;
        if m.v != 1 {
            return Err(format!("manifest v{} (this init reads v1)", m.v));
        }
        if m.arch != ARCH {
            return Err(format!("manifest is for {} (this init is {ARCH})", m.arch));
        }
        if m.rows.is_empty() || m.rows.len() > 64 {
            return Err("manifest needs 1..=64 rows".into());
        }
        for (id, r) in &m.rows {
            if !crate::settings::plain_name(id) {
                return Err(format!("manifest row {id:?} is not a plain name"));
            }
            let under = ROOTS
                .iter()
                .any(|root| r.path.strip_prefix(root).is_some_and(|rest| !rest.is_empty())) ||
                EXACT.contains(&r.path.as_str());
            if !under ||
                r.path.len() > 128 ||
                r.path.split('/').any(|p| p == "." || p == "..") ||
                !r.path.bytes().all(|c| c.is_ascii_graphic())
            {
                return Err(format!(
                    "manifest row {id:?}: path {:?} is not a plain absolute path under {ROOTS:?}",
                    r.path
                ));
            }
            if !hex_sha256(&r.sha256) {
                return Err(format!("manifest row {id:?}: sha256 is not 64 lowercase hex digits"));
            }
        }
        if !m.rows.contains_key("swarm") {
            return Err("manifest has no swarm row".into());
        }
        Ok(m)
    }

    /// `launches_digest`: sha256 over the canonical bytes (sorted keys, no whitespace, non-ASCII
    /// escaped) of the manifest, as `docs/GUEST-IMAGE.md` §3 has the build compute it.
    pub fn digest(bytes: &[u8]) -> Result<String, String> {
        let v: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        Ok(hex(&Sha256::digest(openswarm_proto::canonical(&v).as_bytes())))
    }

    pub fn row(&self, id: &str) -> Result<&Row, String> {
        self.rows.get(id).ok_or_else(|| format!("no launch-manifest row {id:?}"))
    }
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A row's executable, opened and checked on its descriptor (Linux). The descriptor is what gets
/// exec'd. Init pins once and keeps the descriptor (`episode::Service::pin`): hashing ~100 MiB on
/// every launch put the whole client through SHA-256 at the moment every agent starts (#12).
#[cfg(target_os = "linux")]
pub mod pinned {
    use super::{hex, Row};
    use sha2::{Digest, Sha256};
    use std::{
        io::Read,
        os::{fd::OwnedFd, unix::fs::MetadataExt},
    };

    /// The largest executable init will hash (nanocodex is ~100 MiB).
    const MAX_EXE: u64 = 512 << 20;

    pub struct Pinned {
        pub fd: OwnedFd,
        /// The descriptor's inode as it was hashed ([`Identity`]); [`Pinned::unchanged`] compares.
        identity: Identity,
    }

    /// What a write to the hashed inode must change: device, inode, size, and the modification and
    /// status-change times to the nanosecond. No write leaves `ctime` as it was (userspace cannot
    /// set it), so an inode whose identity still matches holds the bytes that were hashed.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Identity {
        dev: u64,
        ino: u64,
        len: u64,
        mtime: (i64, i64),
        ctime: (i64, i64),
    }

    impl Identity {
        fn of(md: &std::fs::Metadata) -> Identity {
            Identity {
                dev: md.dev(),
                ino: md.ino(),
                len: md.len(),
                mtime: (md.mtime(), md.mtime_nsec()),
                ctime: (md.ctime(), md.ctime_nsec()),
            }
        }
    }

    impl Pinned {
        /// Whether the pinned descriptor's inode is still the one that was hashed (one `fstat`,
        /// no read). A launch reuses a pin only while this holds; otherwise it pins afresh.
        pub fn unchanged(&self) -> bool {
            let f = std::fs::File::from(match self.fd.try_clone() {
                Ok(fd) => fd,
                Err(_) => return false,
            });
            f.metadata().is_ok_and(|md| Identity::of(&md) == self.identity)
        }
    }

    /// Open `row.path` `O_RDONLY|O_NOFOLLOW|O_CLOEXEC`, then on the descriptor: a regular file, uid
    /// 0, one link, no group/other write, an ELF header (a `#!` script cannot be run through
    /// `execveat` on a close-on-exec descriptor), and the row's sha256. Nothing is decided from
    /// the path after the open.
    pub fn open(row: &Row) -> Result<Pinned, String> {
        use std::os::unix::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NOCTTY)
            .open(&row.path)
            .map_err(|e| format!("{}: open: {e}", row.path))?;
        let md = f.metadata().map_err(|e| format!("{}: fstat: {e}", row.path))?;
        if !md.is_file() {
            return Err(format!("{}: not a regular file", row.path));
        }
        if md.uid() != 0 || md.nlink() != 1 || md.mode() & 0o022 != 0 {
            return Err(format!(
                "{}: uid {} nlink {} mode {:o}: must be root's, one link, not group/other-writable",
                row.path,
                md.uid(),
                md.nlink(),
                md.mode() & 0o7777
            ));
        }
        if md.len() > MAX_EXE {
            return Err(format!("{}: {} bytes is over {MAX_EXE}", row.path, md.len()));
        }
        let mut h = Sha256::new();
        let mut r = &f;
        let mut buf = vec![0u8; 1 << 16];
        let mut first = [0u8; 4];
        let mut seen = 0usize;
        loop {
            let n = r.read(&mut buf).map_err(|e| format!("{}: read: {e}", row.path))?;
            if n == 0 {
                break;
            }
            for &b in &buf[..n] {
                if seen < 4 {
                    first[seen] = b;
                    seen += 1;
                }
            }
            h.update(&buf[..n]);
        }
        if seen < 4 || first != [0x7f, b'E', b'L', b'F'] {
            return Err(format!("{}: not an ELF executable (scripts cannot be pinned)", row.path));
        }
        let got = hex(&h.finalize());
        if got != row.sha256 {
            return Err(format!("{}: sha256 {got} is not the manifest's {}", row.path, row.sha256));
        }
        // the inode must not have changed while it was read
        let identity = Identity::of(&md);
        let after = f.metadata().map_err(|e| format!("{}: fstat: {e}", row.path))?;
        if Identity::of(&after) != identity {
            return Err(format!("{}: changed while it was hashed", row.path));
        }
        Ok(Pinned { fd: f.into(), identity })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Write;

        fn pin(path: &std::path::Path) -> Pinned {
            let f = std::fs::File::open(path).unwrap();
            let identity = Identity::of(&f.metadata().unwrap());
            Pinned { fd: f.into(), identity }
        }

        #[test]
        fn a_pin_holds_until_its_inode_is_written() {
            let dir = std::env::temp_dir().join(format!("pin-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("exe");
            std::fs::write(&path, b"\x7fELF one").unwrap();
            let p = pin(&path);
            assert!(p.unchanged(), "nothing touched the inode");
            assert!(p.unchanged(), "a check reads nothing and changes nothing");
            // same size, same bytes count: only the times move
            std::thread::sleep(std::time::Duration::from_millis(20));
            let mut w = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            w.write_all(b"\x7fELF two").unwrap();
            drop(w);
            assert!(!p.unchanged(), "a write in place is seen");
            // unlinking the path changes the pinned inode's link count, so its ctime moves too
            let q = pin(&path);
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::remove_file(&path).unwrap();
            assert!(!q.unchanged(), "an unlinked pin is pinned afresh");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> String {
        format!(
            r#"{{"v":1,"arch":"{ARCH}","rows":{{"swarm":{{"path":"/usr/local/bin/swarm","sha256":"{}"}},"sh":{{"path":"/usr/bin/dash","sha256":"{}"}}}}}}"#,
            "a".repeat(64),
            "b".repeat(64)
        )
    }

    #[test]
    fn a_good_manifest_parses_and_digests_canonically() {
        let m = Manifest::parse(good().as_bytes()).unwrap();
        assert_eq!(m.row("sh").unwrap().path, "/usr/bin/dash");
        assert!(m.row("nanocodex").is_err());
        // Same content, other spacing and key order: the same digest (sorted canonical bytes).
        let spaced = good().replace(",", " , ").replace("{\"v\":1", "{ \"v\" : 1");
        assert_eq!(
            Manifest::digest(good().as_bytes()).unwrap(),
            Manifest::digest(spaced.as_bytes()).unwrap()
        );
        let reordered = format!(
            r#"{{"rows":{{"sh":{{"sha256":"{}","path":"/usr/bin/dash"}},"swarm":{{"sha256":"{}","path":"/usr/local/bin/swarm"}}}},"arch":"{ARCH}","v":1}}"#,
            "b".repeat(64),
            "a".repeat(64)
        );
        assert_eq!(
            Manifest::digest(good().as_bytes()).unwrap(),
            Manifest::digest(reordered.as_bytes()).unwrap()
        );
        assert_eq!(Manifest::digest(good().as_bytes()).unwrap().len(), 64);
    }

    #[test]
    fn bad_manifests_refuse() {
        let e = |s: String| Manifest::parse(s.as_bytes()).unwrap_err();
        assert!(e(good().replace("\"v\":1", "\"v\":2")).contains("v2"));
        assert!(e(good().replace(ARCH, "mips")).contains("mips"));
        assert!(e(good().replace("/usr/bin/dash", "/bin/sh")).contains("not a plain absolute path"));
        assert!(e(good().replace("/usr/bin/dash", "/usr/bin/../bin/dash"))
            .contains("not a plain absolute path"));
        assert!(
            e(good().replace("/usr/bin/dash", "/work/sh")).contains("not a plain absolute path")
        );
        assert!(e(good().replace("/usr/bin/dash", "/opt/python/bin/python3.13"))
            .contains("not a plain absolute path"));
        assert!(Manifest::parse(
            good().replace("/usr/bin/dash", "/opt/python/bin/python3.12").as_bytes()
        )
        .is_ok());
        assert!(e(good().replace(&"b".repeat(64), &"B".repeat(64))).contains("lowercase hex"));
        assert!(e(good().replace("\"sh\"", "\"../sh\"")).contains("plain name"));
        assert!(e(good().replace("\"swarm\"", "\"swarmm\"")).contains("no swarm row"));
        assert!(e(good().replace("\"arch\"", "\"extra\":1,\"arch\"")).contains("unknown field"));
        assert!(e(good() + "{}").contains("after"));
        assert!(e(good().replace("\"sh\"", "\"swarm\"")).contains("duplicate"));
    }
}
