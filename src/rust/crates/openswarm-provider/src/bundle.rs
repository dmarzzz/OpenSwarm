//! The bundle (SPEC §3): a sealed run as one POSIX ustar file, written by hand (the workspace has
//! no tar crate). Deterministic: members in a fixed order, mode 0644, uid and gid 0, no user
//! names, and every mtime the run's seal time, so the same run always gives the same bytes and a
//! `Range` request can be answered from a rebuilt copy.
//!
//! **Only collector-built members.** Raw producer records carry key-file paths, observer
//! endpoints and socket paths; until native's public projections (SPEC §6 N1 to N4) exist, the
//! bundle holds only what the collector built: `plan.json` (the `run.plan` event's body),
//! `stream.jsonl` (the built log up to the cursor), `row.json`, `snapshot.json`, and last
//! `bundle.json`, this file's table: every member's name, size and sha256, and the names and
//! sha256s the producer's manifest lists for its records, so a hub can fetch and check those
//! elsewhere. The manifest is read for that table only and is not itself a member. The one
//! exception is `records/bodies.jsonl`, the gateway's call bodies (SPEC §9.2), copied when the
//! manifest lists it and its bytes match the manifest's digest: its lines are built by the gateway
//! from bodies only, never headers, paths or the key.
//!
//! [`Tar`] writes each member straight into the one output buffer: no member is held twice.

use std::io;

use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};

/// The bundle's own table schema.
pub const SCHEMA: &str = "openswarm.bundle/1";
/// The largest bundle built in memory.
pub const MAX_BYTES: u64 = 1 << 30;

/// Why a bundle was not built.
#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    /// Larger than [`MAX_BYTES`].
    #[error("the bundle would exceed {MAX_BYTES} bytes")]
    TooLarge,
    /// A file could not be read.
    #[error("{0}")]
    Io(#[from] io::Error),
}

/// A tar being written.
pub struct Tar {
    out: Vec<u8>,
    mtime: u64,
    table: Vec<Value>,
    missing: Vec<String>,
}

impl Tar {
    /// An empty tar whose members all carry `mtime` (unix seconds).
    pub fn new(mtime: u64) -> Tar {
        Tar { out: Vec::new(), mtime, table: Vec::new(), missing: Vec::new() }
    }

    /// Add `data` as member `name`.
    pub fn add(&mut self, name: &str, data: &[u8]) -> Result<(), BundleError> {
        self.add_with(name, data.len() as u64, |buf| {
            buf.copy_from_slice(data);
            Ok(())
        })
    }

    /// Add member `name` of `size` bytes, which `fill` writes in place in the output. A name
    /// that ustar cannot hold is listed as missing instead.
    pub fn add_with(
        &mut self,
        name: &str,
        size: u64,
        fill: impl FnOnce(&mut [u8]) -> io::Result<()>,
    ) -> Result<(), BundleError> {
        let Some(header) = header(name, size, self.mtime) else {
            self.missing.push(name.to_string());
            return Ok(());
        };
        let padded = size.div_ceil(512) * 512;
        if self.out.len() as u64 + 512 + padded + 1024 > MAX_BYTES {
            return Err(BundleError::TooLarge);
        }
        self.out.extend_from_slice(&header);
        let at = self.out.len();
        self.out.resize(at + padded as usize, 0);
        let body = &mut self.out[at..at + size as usize];
        if let Err(e) = fill(body) {
            self.out.truncate(at - 512);
            return Err(e.into());
        }
        let sha =
            format!("sha256:{}", hex::encode(Sha256::digest(&self.out[at..at + size as usize])));
        self.table.push(json!({"name": name, "size": size, "sha256": sha}));
        Ok(())
    }

    /// Record a member that could not be added.
    pub fn missing(&mut self, name: &str) {
        self.missing.push(name.to_string());
    }

    /// Finish: `bundle.json` with `head`'s fields plus `members`, `missing` and `records`, then
    /// the end-of-archive blocks.
    pub fn finish(
        mut self,
        mut head: Map<String, Value>,
        records: Value,
    ) -> Result<Vec<u8>, BundleError> {
        head.insert("schema".into(), SCHEMA.into());
        head.insert("eventsSchema".into(), "openswarm.events/1".into());
        head.insert("events".into(), "stream.jsonl".into());
        head.insert("members".into(), std::mem::take(&mut self.table).into());
        head.insert("missing".into(), json!(self.missing));
        head.insert("records".into(), records);
        let mut table = serde_json::to_vec_pretty(&Value::Object(head)).unwrap_or_default();
        table.push(b'\n');
        self.add("bundle.json", &table)?;
        self.out.extend_from_slice(&[0; 1024]);
        Ok(self.out)
    }
}

/// The record names and sha256s the producer's manifest lists (`files`), checked: a name of safe
/// components and a `sha256:` digest of 64 hex digits. Others are left out.
pub fn record_table(manifest: &Value) -> Value {
    let mut out = Vec::new();
    for (name, sha) in manifest["files"].as_object().into_iter().flatten() {
        let safe =
            name.split('/').count() <= 8 && name.split('/').all(crate::files::valid_component);
        let sha_ok = sha
            .as_str()
            .and_then(|s| s.strip_prefix("sha256:"))
            .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()));
        if safe && sha_ok {
            out.push(json!({"name": name, "sha256": sha}));
        }
    }
    Value::Array(out)
}

/// The ustar header for a regular file, or `None` when `name` does not fit.
fn header(name: &str, size: u64, mtime: u64) -> Option<[u8; 512]> {
    let (prefix, base) = split_name(name)?;
    let mut h = [0u8; 512];
    h[..base.len()].copy_from_slice(base.as_bytes());
    octal(&mut h[100..108], 0o644);
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], size);
    octal(&mut h[136..148], mtime);
    h[148..156].fill(b' ');
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    let s = format!("{sum:06o}\0 ");
    h[148..156].copy_from_slice(s.as_bytes());
    Some(h)
}

/// `(prefix, name)` for ustar: a name of at most 100 bytes, or one split at a `/` into a prefix
/// of at most 155 and a name of at most 100. `None` when neither fits.
fn split_name(name: &str) -> Option<(&str, &str)> {
    if name.is_empty() || !name.is_ascii() {
        return None;
    }
    if name.len() <= 100 {
        return Some(("", name));
    }
    name.match_indices('/')
        .map(|(i, _)| i)
        .find(|&i| i <= 155 && name.len() - i - 1 <= 100 && i + 1 < name.len())
        .map(|i| (&name[..i], &name[i + 1..]))
}

/// Write `v` as zero-padded octal, NUL-terminated, filling `field`.
fn octal(field: &mut [u8], v: u64) {
    let s = format!("{v:0width$o}\0", width = field.len() - 1);
    field.copy_from_slice(&s.as_bytes()[s.len() - field.len()..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read a tar back: `(name, data)` per member, checking each header's checksum.
    pub fn untar(b: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut at = 0;
        while at + 512 <= b.len() && b[at..at + 512].iter().any(|&x| x != 0) {
            let h = &b[at..at + 512];
            let field = |r: std::ops::Range<usize>| {
                String::from_utf8_lossy(&h[r]).trim_end_matches(['\0', ' ']).to_string()
            };
            let mut hh = h.to_vec();
            hh[148..156].fill(b' ');
            let sum: u32 = hh.iter().map(|&x| u32::from(x)).sum();
            assert_eq!(u32::from_str_radix(&field(148..154), 8).unwrap(), sum);
            assert_eq!(&h[257..263], b"ustar\0");
            let size = u64::from_str_radix(&field(124..135), 8).unwrap() as usize;
            let (prefix, name) = (field(345..500), field(0..100));
            let name = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            out.push((name, b[at + 512..at + 512 + size].to_vec()));
            at += 512 + size.div_ceil(512) * 512;
        }
        out
    }

    #[test]
    fn a_tar_reads_back_and_names_that_do_not_fit_are_missing() {
        let long = format!("{}/{}", "d".repeat(150), "f".repeat(90));
        let too_long = "x".repeat(300);
        let mut t = Tar::new(1_700_000_000);
        t.add("a.json", b"{}").unwrap();
        t.add_with(&long, 1000, |b| {
            b.fill(7);
            Ok(())
        })
        .unwrap();
        t.add(&too_long, b"lost").unwrap();
        let manifest = json!({"files": {"events.jsonl": format!("sha256:{}", "a".repeat(64)),
            "../x": format!("sha256:{}", "b".repeat(64)), "spend.jsonl": "md5:1"}});
        let b = t.finish(Map::new(), record_table(&manifest)).unwrap();
        assert_eq!(b.len() % 512, 0);
        let m = untar(&b);
        let names: Vec<&str> = m.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["a.json", long.as_str(), "bundle.json"]);
        assert_eq!(m[1].1, vec![7; 1000]);
        let table: Value = serde_json::from_slice(&m[2].1).unwrap();
        assert_eq!(table["members"][1]["size"], 1000);
        let sha = format!("sha256:{}", hex::encode(Sha256::digest(vec![7u8; 1000])));
        assert_eq!(table["members"][1]["sha256"], sha);
        assert_eq!(table["missing"], json!([too_long]));
        assert_eq!(
            table["records"],
            json!([{"name": "events.jsonl", "sha256": format!("sha256:{}", "a".repeat(64))}])
        );
    }
}
