//! The world drive, `openswarm.world-drive.v1` (`src/docs/WORLD_DRIVES.md`): the raw block device
//! a custom world reaches its two world guests on. No filesystem: a fixed 64 KiB header (magic,
//! the document length `N` little-endian, zeros; every partition parser that scans from the start
//! of a disk sees only these host-written bytes), then exactly `N` canonical `bundle.json` bytes,
//! then zeros to the next 4096-byte boundary.
//!
//! The drive is a pure function of the document ([`encode`]), so its hash ([`DriveSha256`]) is one
//! value per world. [`decode`] is the one strict reader; the guest hashes the whole device against
//! the registered [`DriveSha256`] before it calls it.

use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::{parse, Bundle, BundleSha256, DriveSha256, MAX_BUNDLE};

/// The first eight bytes of every world drive.
pub const MAGIC: &[u8; 8] = b"OSWDRV01";
/// The header: the document starts here.
pub const HEADER: usize = 64 << 10;
/// The drive is a multiple of this.
pub const ALIGN: usize = 4096;
/// The largest world drive: the header and the largest document (a multiple of [`ALIGN`]).
pub const MAX_WORLD_DRIVE: usize = HEADER + MAX_BUNDLE;

/// Why bytes are not a world drive. No variant carries drive content.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DriveError {
    /// Over [`MAX_WORLD_DRIVE`].
    #[error("world drive: larger than {MAX_WORLD_DRIVE} bytes ({bytes})")]
    TooLarge {
        /// What was given.
        bytes: usize,
    },
    /// Shorter than a header, or a different magic.
    #[error("world drive: not an openswarm.world-drive.v1 (bad header)")]
    Header,
    /// `N` is zero or over [`MAX_BUNDLE`].
    #[error("world drive: document length {0} is not 1 to {MAX_BUNDLE}")]
    DocumentLength(u64),
    /// The drive is not exactly the header plus the document rounded up to [`ALIGN`].
    #[error("world drive: length {actual} is not {expected}")]
    Length {
        /// What the header implies.
        expected: usize,
        /// What was given.
        actual: usize,
    },
    /// A header or tail byte that must be zero is not.
    #[error("world drive: padding is not zero")]
    Padding,
    /// The document is not a bundle.
    #[error("world drive: bundle.json: {0}")]
    Bundle(#[from] crate::BundleError),
    /// The whole drive's hash is not the registered one (checked before any decoding).
    #[error("world drive sha256 {actual} is not the registered {expected}")]
    DriveDigest {
        /// What was registered.
        expected: String,
        /// What the drive hashes to.
        actual: String,
    },
    /// The document's digest is not the registered one.
    #[error("world drive digest {actual} is not the registered {expected}")]
    Digest {
        /// What was registered.
        expected: String,
        /// What the drive holds.
        actual: String,
    },
}

/// The drive bytes of a document. The document must already be a canonical bundle ([`parse`]).
pub fn encode(document: &[u8]) -> Result<Vec<u8>, DriveError> {
    parse(document)?;
    let mut out = vec![0u8; size_for(document.len())];
    out[..8].copy_from_slice(MAGIC);
    out[8..16].copy_from_slice(&(document.len() as u64).to_le_bytes());
    out[HEADER..HEADER + document.len()].copy_from_slice(document);
    Ok(out)
}

/// The whole drive's length for a document of `n` bytes.
pub fn size_for(n: usize) -> usize {
    HEADER + n.div_ceil(ALIGN) * ALIGN
}

/// The document length from the first 16 bytes, checked: magic and `1..=MAX_BUNDLE`.
fn header(first: &[u8]) -> Result<usize, DriveError> {
    if first.len() < 16 || &first[..8] != MAGIC {
        return Err(DriveError::Header);
    }
    let n = u64::from_le_bytes(first[8..16].try_into().map_err(|_| DriveError::Header)?);
    if n == 0 || n > MAX_BUNDLE as u64 {
        return Err(DriveError::DocumentLength(n));
    }
    Ok(n as usize)
}

/// SHA-256 of `bytes`, 64 lowercase hex (a document's `bundle_sha256`, a drive's
/// `drive_sha256`).
pub fn sha256(document: &[u8]) -> String {
    hex::encode(Sha256::digest(document))
}

/// A decoded world drive: the parsed bundle, its document bytes and the drive's own hash.
#[derive(Debug, Clone)]
pub struct Decoded {
    /// The parsed, canonical bundle.
    pub bundle: Bundle,
    /// The canonical `bundle.json` bytes.
    pub document: Vec<u8>,
    /// SHA-256 of the whole drive.
    pub drive_sha256: DriveSha256,
}

impl Decoded {
    /// The document digest (`bundle_sha256`).
    pub fn bundle_sha256(&self) -> &BundleSha256 {
        self.bundle.digest()
    }
}

/// Strictly decode a whole drive: size bound, header, exact length, zero padding, then the
/// bundle rules (strict JSON, canonical bytes, manifest and files).
pub fn decode(drive: &[u8]) -> Result<Decoded, DriveError> {
    if drive.len() > MAX_WORLD_DRIVE {
        return Err(DriveError::TooLarge { bytes: drive.len() });
    }
    let n = header(drive)?;
    let expected = size_for(n);
    if drive.len() != expected {
        return Err(DriveError::Length { expected, actual: drive.len() });
    }
    if drive[16..HEADER].iter().chain(&drive[HEADER + n..]).any(|b| *b != 0) {
        return Err(DriveError::Padding);
    }
    let document = drive[HEADER..HEADER + n].to_vec();
    let bundle = parse(&document)?;
    Ok(Decoded { bundle, document, drive_sha256: DriveSha256(hex::encode(Sha256::digest(drive))) })
}

/// The guest's order: hash the whole drive and compare it with the registered `drive_sha256`
/// before any byte is decoded; only then [`decode`], and require the document digest to be
/// `bundle_sha256` as well.
pub fn verify(
    drive: &[u8],
    drive_sha256: &str,
    bundle_sha256: &str,
) -> Result<Decoded, DriveError> {
    if drive.len() > MAX_WORLD_DRIVE {
        return Err(DriveError::TooLarge { bytes: drive.len() });
    }
    let actual = sha256(drive);
    if actual != drive_sha256 {
        return Err(DriveError::DriveDigest {
            expected: drive_sha256.chars().take(64).collect(),
            actual,
        });
    }
    let d = decode(drive)?;
    if d.bundle_sha256().as_str() != bundle_sha256 {
        return Err(DriveError::Digest {
            expected: bundle_sha256.chars().take(64).collect(),
            actual: d.bundle_sha256().as_str().into(),
        });
    }
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ECHO: &[u8] = include_bytes!("../../../tests/fixtures/bundle-echo/bundle.json");

    #[test]
    fn a_drive_round_trips_and_is_one_value_per_document() {
        let a = encode(ECHO).unwrap();
        assert_eq!(a, encode(ECHO).unwrap(), "byte-identical every time");
        assert_eq!(a.len() % ALIGN, 0);
        assert_eq!(a.len(), HEADER + ECHO.len().div_ceil(ALIGN) * ALIGN);
        assert_eq!(&a[..8], MAGIC);
        let d = decode(&a).unwrap();
        assert_eq!(d.document, ECHO);
        assert_eq!(d.bundle_sha256().as_str(), sha256(ECHO));
        assert_eq!(d.drive_sha256.as_str(), hex::encode(Sha256::digest(&a)));
        verify(&a, d.drive_sha256.as_str(), &sha256(ECHO)).unwrap();
    }

    #[test]
    fn every_malformed_drive_is_refused() {
        let good = encode(ECHO).unwrap();
        let mut bad = good.clone();
        bad[0] = b'X';
        assert_eq!(decode(&bad).unwrap_err(), DriveError::Header);
        assert_eq!(decode(&good[..10]).unwrap_err(), DriveError::Header);
        bad = good.clone();
        bad[8..16].copy_from_slice(&0u64.to_le_bytes());
        assert_eq!(decode(&bad).unwrap_err(), DriveError::DocumentLength(0));
        bad[8..16].copy_from_slice(&(MAX_BUNDLE as u64 + 1).to_le_bytes());
        assert!(matches!(decode(&bad).unwrap_err(), DriveError::DocumentLength(_)));
        bad = good.clone();
        bad.extend_from_slice(&[0; ALIGN]);
        assert!(matches!(decode(&bad).unwrap_err(), DriveError::Length { .. }));
        bad = good.clone();
        bad[100] = 1;
        assert_eq!(decode(&bad).unwrap_err(), DriveError::Padding);
        bad = good.clone();
        *bad.last_mut().unwrap() = b' ';
        assert_eq!(decode(&bad).unwrap_err(), DriveError::Padding);
        assert!(matches!(
            decode(&vec![0; MAX_WORLD_DRIVE + 1]).unwrap_err(),
            DriveError::TooLarge { .. }
        ));
        // a non-canonical document is not a bundle, so it never becomes a drive
        let spaced = b"{ \"a\": 1 }";
        assert!(matches!(encode(spaced).unwrap_err(), DriveError::Bundle(_)));
        // a swapped drive: valid, but another world
        let other = String::from_utf8(ECHO.to_vec()).unwrap().replace("Echo", "Ohce");
        let swapped = encode(other.as_bytes()).unwrap();
        let pin = sha256(&good);
        assert!(matches!(
            verify(&swapped, &pin, &sha256(ECHO)).unwrap_err(),
            DriveError::DriveDigest { .. }
        ));
        // the drive pin and the document pin must agree with each other as well
        assert!(matches!(
            verify(&good, &pin, &sha256(other.as_bytes())).unwrap_err(),
            DriveError::Digest { .. }
        ));
    }
}
