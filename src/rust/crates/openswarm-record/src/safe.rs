//! Safe reads of record files, as the legacy reader did them (`replay.py::_read`,
//! `bounded_replay.py::_read`): open with `O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC` (a planted symlink
//! fails to open, a FIFO cannot hang the open), then judge the *descriptor* with `fstat`: a regular
//! file only (never a FIFO, device, socket or directory), one name (a hard-link count above one is
//! a substitution), no larger than its bound, and the same size after the read. Every read charges
//! a shared byte budget, so a record cannot exceed [`MAX_EVIDENCE_BYTES`] in total.
//!
//! No `unsafe`: the flags go through [`std::os::unix::fs::OpenOptionsExt`], the stat through
//! [`std::os::unix::fs::MetadataExt`].

use std::{
    fs::File,
    io::Read,
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use crate::error::RecordError;

/// Every record file read for one replay, together: 64 MiB (the legacy reader's
/// `MAX_EVIDENCE_BYTES`).
pub const MAX_EVIDENCE_BYTES: u64 = 64 << 20;

/// What is left of a record's byte budget.
#[derive(Debug)]
pub struct Budget {
    left: u64,
}

impl Budget {
    /// A fresh budget of `total` bytes.
    pub fn new(total: u64) -> Budget {
        Budget { left: total }
    }

    /// Bytes still allowed.
    pub fn left(&self) -> u64 {
        self.left
    }

    fn charge(&mut self, path: &Path, n: u64) -> Result<(), RecordError> {
        match self.left.checked_sub(n) {
            Some(l) => {
                self.left = l;
                Ok(())
            }
            None => Err(RecordError::UnsafeFile {
                path: path.to_path_buf(),
                op: "size",
                why: format!("the record exceeds its {MAX_EVIDENCE_BYTES} byte budget"),
                source: None,
            }),
        }
    }
}

fn unsafe_file(
    path: &Path,
    op: &'static str,
    why: impl Into<String>,
    source: Option<std::io::Error>,
) -> RecordError {
    RecordError::UnsafeFile { path: path.to_path_buf(), op, why: why.into(), source }
}

/// Open `path` for a safe read and judge the descriptor. `max` bounds the file's size.
pub fn open(path: &Path, max: u64) -> Result<File, RecordError> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| {
            let why = match e.raw_os_error() {
                Some(code) if code == libc::ELOOP => {
                    "a symlink is never read as a record file".to_string()
                }
                Some(code) if code == libc::ENOENT => "missing: a required record file".to_string(),
                _ => e.to_string(),
            };
            unsafe_file(path, "open", why, Some(e))
        })?;
    let m = f.metadata().map_err(|e| unsafe_file(path, "fstat", e.to_string(), Some(e)))?;
    let t = m.file_type();
    if !t.is_file() {
        let what = if t.is_fifo() {
            "a FIFO"
        } else if t.is_char_device() || t.is_block_device() {
            "a device"
        } else if t.is_socket() {
            "a socket"
        } else if t.is_dir() {
            "a directory"
        } else if t.is_symlink() {
            "a symlink"
        } else {
            "not a regular file"
        };
        return Err(unsafe_file(
            path,
            "fstat",
            format!("{what}: only a regular file is read as a record file"),
            None,
        ));
    }
    if m.nlink() > 1 {
        return Err(unsafe_file(
            path,
            "fstat",
            format!("{} names (hard links): a record file has one", m.nlink()),
            None,
        ));
    }
    if m.len() > max {
        return Err(unsafe_file(
            path,
            "size",
            format!("{} bytes, over the {max} byte bound", m.len()),
            None,
        ));
    }
    Ok(f)
}

/// The whole file, at most `max` bytes and within `budget`, unchanged in size while read.
pub fn read(path: &Path, max: u64, budget: &mut Budget) -> Result<Vec<u8>, RecordError> {
    let max = max.min(budget.left());
    let mut f = open(path, max)?;
    let before =
        f.metadata().map_err(|e| unsafe_file(path, "fstat", e.to_string(), Some(e)))?.len();
    let mut raw = Vec::with_capacity(before as usize);
    (&mut f)
        .take(max + 1)
        .read_to_end(&mut raw)
        .map_err(|e| unsafe_file(path, "read", e.to_string(), Some(e)))?;
    if raw.len() as u64 > max {
        return Err(unsafe_file(path, "size", format!("over the {max} byte bound"), None));
    }
    let after = f.metadata().map_err(|e| unsafe_file(path, "fstat", e.to_string(), Some(e)))?.len();
    if raw.len() as u64 != before || after != before {
        return Err(unsafe_file(path, "read", "the file changed while it was read", None));
    }
    budget.charge(path, raw.len() as u64)?;
    Ok(raw)
}

/// Whether `path` exists as anything at all (a symlink included), without following it.
pub fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// A path under the run directory, by record file name.
pub fn in_run(run: &Path, name: &str) -> PathBuf {
    run.join(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("osr-safe-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn regular_files_within_bounds() {
        let d = dir("ok");
        let p = d.join("a.json");
        std::fs::write(&p, b"{}\n").unwrap();
        let mut b = Budget::new(10);
        assert_eq!(read(&p, 100, &mut b).unwrap(), b"{}\n");
        assert_eq!(b.left(), 7);
        let e = read(&p, 2, &mut b).unwrap_err();
        assert!(matches!(e, RecordError::UnsafeFile { op: "size", .. }), "{e}");
        let mut small = Budget::new(2);
        let e = read(&p, 100, &mut small).unwrap_err();
        assert!(matches!(e, RecordError::UnsafeFile { op: "size", .. }), "{e}");
        let e = read(&d.join("none"), 100, &mut b).unwrap_err();
        assert!(e.to_string().contains("missing"), "{e}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn symlinks_fifos_and_hard_links_are_refused() {
        let d = dir("sub");
        let real = d.join("real.jsonl");
        std::fs::write(&real, b"{\"a\":1}\n").unwrap();
        let mut b = Budget::new(MAX_EVIDENCE_BYTES);

        let link = d.join("link.jsonl");
        symlink(&real, &link).unwrap();
        let e = read(&link, 100, &mut b).unwrap_err();
        assert!(
            matches!(&e, RecordError::UnsafeFile { op: "open", .. }) &&
                e.to_string().contains("symlink"),
            "{e}"
        );
        assert!(std::error::Error::source(&e).is_some());

        let fifo = d.join("fifo.jsonl");
        let st = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(st.success());
        let e = read(&fifo, 100, &mut b).unwrap_err();
        assert!(e.to_string().contains("a FIFO"), "{e}");

        let hard = d.join("hard.jsonl");
        match std::fs::hard_link(&real, &hard) {
            Ok(()) => {
                let e = read(&hard, 100, &mut b).unwrap_err();
                assert!(e.to_string().contains("hard links"), "{e}");
                let e = read(&real, 100, &mut b).unwrap_err();
                assert!(e.to_string().contains("hard links"), "{e}");
            }
            Err(e) => eprintln!("hard links not supported here ({e}): that case is skipped"),
        }

        let e = read(&d, 100, &mut b).unwrap_err();
        assert!(e.to_string().contains("a directory"), "{e}");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
