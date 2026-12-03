//! Reading the provider key and the edge secret under an explicit policy (docs/RUST_ACCOUNTING.md
//! "Provider key file"). `dev`: the file is the gateway's own, mode `0600` or stricter. `native`:
//! root registration minted it root-owned `0440` with the gateway's dedicated group under
//! root-owned ancestors. Either way: a no-follow walk, checks on the opened descriptor, a bounded
//! read, and a message that names the path and the rule, never the bytes. `openswarm-service-auth`
//! has no sealed reader yet; when it lands this module delegates to it.

use std::path::Path;

use serde::Deserialize;

use crate::{
    safeopen::{self, DirRule, FileRule, Owner},
    sys,
};

/// Which policy the secret files are under. Recorded in the journal header as `secrets`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(tag = "policy", rename_all = "lowercase", deny_unknown_fields)]
pub enum SecretsPolicy {
    /// Own-uid files, `0600` or stricter, under ancestors owned by root or the gateway.
    #[default]
    Dev,
    /// Root-owned `0440` files with the gateway's service group, under root-owned ancestors.
    Native { gid: u32 },
}

impl SecretsPolicy {
    pub fn name(self) -> &'static str {
        match self {
            SecretsPolicy::Dev => "dev",
            SecretsPolicy::Native { .. } => "native",
        }
    }
}

/// A refused secret file: the path and the rule. The content is never read into a message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("secret file {path}: {why}")]
pub struct SecretError {
    pub path: String,
    pub why: String,
}

/// Read a secret file of at most `max` bytes whose ASCII-trimmed content is at least `min` bytes.
pub fn read_secret(
    path: &Path,
    policy: SecretsPolicy,
    max: u64,
    min: usize,
) -> Result<Vec<u8>, SecretError> {
    let err = |u: safeopen::Unsafe| SecretError { path: u.path.display().to_string(), why: u.why };
    let (dir, name) = safeopen::split(path).map_err(err)?;
    let me = sys::euid();
    let (dir_rule, file_rule) = match policy {
        SecretsPolicy::Dev => (
            DirRule { owner: Owner::RootOrUid(me), allow_sticky: true },
            FileRule {
                owner: Owner::Uid(me),
                gid: None,
                exact_mode: None,
                no_group_other: true,
                max_size: max,
            },
        ),
        SecretsPolicy::Native { gid } => (
            DirRule { owner: Owner::Root, allow_sticky: false },
            FileRule {
                owner: Owner::Root,
                gid: Some(gid),
                exact_mode: Some(0o440),
                no_group_other: true,
                max_size: max,
            },
        ),
    };
    // the directory is only an `openat` base: a 0711 native secrets directory is traversable, not
    // listable
    let dfd = safeopen::walk_traverse(&dir, dir_rule).map_err(err)?;
    let file =
        safeopen::open_in(&dfd, name, libc::O_RDONLY | libc::O_NONBLOCK, 0).map_err(|e| {
            SecretError { path: path.display().to_string(), why: format!("cannot open: {e}") }
        })?;
    safeopen::check_file(&file, path, file_rule).map_err(err)?;
    let mut raw = Vec::new();
    use std::io::Read as _;
    file.take(max + 1).read_to_end(&mut raw).map_err(|e| SecretError {
        path: path.display().to_string(),
        why: format!("cannot read: {e}"),
    })?;
    if raw.len() as u64 > max {
        return Err(SecretError {
            path: path.display().to_string(),
            why: format!("larger than {max} bytes"),
        });
    }
    let trimmed = raw.trim_ascii();
    if trimmed.len() < min {
        return Err(SecretError {
            path: path.display().to_string(),
            why: format!("shorter than {min} bytes"),
        });
    }
    Ok(trimmed.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The native run's `secrets/` is root 0711 (traversable, not listable): the gateway uid must
    /// still read its own key there. mapint-real (2026-10-14) failed at gateway start with
    /// EACCES opening the directory.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_traversable_unlistable_directory_still_serves_the_secret() {
        let dir = crate::testdir::new("secrets-0311");
        let key = dir.join("provider.key");
        std::fs::write(&key, "sk-0123456789abcdef\n").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        // owner write+search, no read: an O_RDONLY open of the directory fails even for its owner
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o311)).unwrap();
        assert!(std::fs::read_dir(&dir).is_err(), "the directory is not listable");
        let got = read_secret(&key, SecretsPolicy::Dev, 4096, 8);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(got.unwrap(), b"sk-0123456789abcdef");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dev_policy_checks_type_owner_links_mode_and_size() {
        let dir = crate::testdir::new("secrets");
        let key = dir.join("key");
        std::fs::write(&key, "  sk-0123456789abcdef\n").unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_secret(&key, SecretsPolicy::Dev, 4096, 8).unwrap(), b"sk-0123456789abcdef");
        let why = |p: &Path| read_secret(p, SecretsPolicy::Dev, 4096, 8).unwrap_err().why;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(why(&key).contains("group or others"));
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&key, dir.join("link")).unwrap();
        assert!(why(&dir.join("link")).contains("cannot open"), "symlink");
        std::fs::hard_link(&key, dir.join("hard")).unwrap();
        assert!(why(&key).contains("link count 2"));
        std::fs::remove_file(dir.join("hard")).unwrap();
        assert!(
            why(&dir).contains("not a regular file") || why(&dir).contains("cannot open"),
            "directory"
        );
        std::fs::write(dir.join("big"), vec![b'a'; 4097]).unwrap();
        std::fs::set_permissions(dir.join("big"), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(why(&dir.join("big")).contains("over the 4096 byte bound"));
        std::fs::write(dir.join("empty"), "\n").unwrap();
        std::fs::set_permissions(dir.join("empty"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        assert!(why(&dir.join("empty")).contains("shorter than 8 bytes"));
        let err = read_secret(&key, SecretsPolicy::Native { gid: 0 }, 4096, 8).unwrap_err();
        assert!(
            err.why.contains("not an allowed owner") || err.why.contains("not the expected owner"),
            "{err}"
        );
        assert!(!format!("{err}").contains("sk-0123"), "never the content");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
