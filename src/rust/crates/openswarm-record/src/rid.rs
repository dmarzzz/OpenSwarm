//! The run id, `rid` (LIVE_API §3, ADR-0006): a ULID minted when a run is planned, so two runs
//! started in the same second on two controllers never collide and need no coordination. The run
//! directory keeps its human name (`market-8-20261013t120000z`, `r1016-143000`), recorded as the
//! run's `sourceName`; the rid is what every event envelope, row, plan and archive notice carries.
//!
//! A run recorded before rids were minted gets `imp-<digest>`: `imp-` plus the hex of the record
//! digest over its manifest's file table, so the same old record always maps to the same rid.

use std::io::{self, Read as _};

/// Crockford's base32 alphabet, the ULID encoding: no I, L, O or U.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// A ULID: 48 bits of unix milliseconds, then 80 random bits, as 26 Crockford base32 characters.
pub const ULID_LEN: usize = 26;

/// Mint a rid at `unix_ms` with randomness from `/dev/urandom`. Fails only when the random source
/// cannot be read; a rid is never made from a weaker source.
pub fn mint(unix_ms: u64) -> io::Result<String> {
    let mut random = [0u8; 10];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(encode(unix_ms, random))
}

/// [`mint`] at the wall clock now.
pub fn mint_now() -> io::Result<String> {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    mint(ms)
}

/// The ULID of `unix_ms` (its low 48 bits) and `random`, as text.
pub fn encode(unix_ms: u64, random: [u8; 10]) -> String {
    let mut bits: u128 = u128::from(unix_ms & ((1 << 48) - 1)) << 80;
    for (i, b) in random.iter().enumerate() {
        bits |= u128::from(*b) << (72 - 8 * i);
    }
    let mut out = [b'0'; ULID_LEN];
    for (i, c) in out.iter_mut().rev().enumerate() {
        *c = ALPHABET[((bits >> (5 * i)) & 31) as usize];
    }
    String::from_utf8(out.to_vec()).expect("the alphabet is ASCII")
}

/// Whether `s` is a ULID: 26 Crockford base32 characters whose first is at most `7` (the top two
/// bits of the 130 are zero).
pub fn is_ulid(s: &str) -> bool {
    s.len() == ULID_LEN &&
        s.bytes().all(|b| ALPHABET.contains(&b)) &&
        s.as_bytes().first().is_some_and(|b| (b'0'..=b'7').contains(b))
}

/// The rid of a run recorded before rids were minted: `imp-` plus the hex of its record digest,
/// given as `sha256:<64 hex>`. `None` for anything else, never a guessed rid.
pub fn imported(digest: &str) -> Option<String> {
    let hex = digest.strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
        .then(|| format!("imp-{hex}"))
}

/// Whether `s` is a rid this crate mints: a ULID or an `imp-<hex>` import id.
pub fn is_rid(s: &str) -> bool {
    is_ulid(s) ||
        s.strip_prefix("imp-").is_some_and(|hex| {
            hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn encodes_the_ulid_reference_layout() {
        // the ULID spec's maximum time, 2^48 - 1, and zero randomness
        assert_eq!(encode((1 << 48) - 1, [0; 10]), "7ZZZZZZZZZ0000000000000000");
        assert_eq!(encode(0, [0xff; 10]), "0000000000ZZZZZZZZZZZZZZZZ");
        // 2026-10-16T14:30:00Z
        let t = encode(1_792_161_000_000, [0; 10]);
        assert!(is_ulid(&t), "{t}");
        assert_eq!(&t[10..], "0000000000000000");
        // higher time sorts later, as text
        assert!(encode(1_792_161_000_001, [0; 10]) > t);
    }

    #[test]
    fn two_mints_in_the_same_millisecond_differ() {
        let ms = 1_792_161_000_000;
        let ids: HashSet<String> = (0..64).map(|_| mint(ms).unwrap()).collect();
        assert_eq!(ids.len(), 64);
        for id in &ids {
            assert!(is_ulid(id) && is_rid(id), "{id}");
            assert_eq!(&id[..10], &encode(ms, [0; 10])[..10], "same time prefix: {id}");
        }
        assert!(is_ulid(&mint_now().unwrap()));
    }

    #[test]
    fn imported_ids_come_from_the_record_digest_only() {
        let hex = "846b543be0a9d12ccd158bf3eb426ec723d11a8767e0732b1003b867667331f4";
        let id = imported(&format!("sha256:{hex}")).unwrap();
        assert_eq!(id, format!("imp-{hex}"));
        assert!(is_rid(&id) && !is_ulid(&id));
        assert_eq!(imported(hex), None, "no prefix");
        assert_eq!(imported("sha256:abc"), None, "short");
        assert_eq!(imported(&format!("sha256:{}", hex.to_uppercase())), None, "not canonical");
        for bad in [
            "",
            "nanocodex-5-60s",
            "imp-",
            "01K7P8Q4F3ZV8X2J9NBW6T5RC",
            "ILOU000000000000000000000",
        ] {
            assert!(!is_rid(bad), "{bad}");
        }
    }
}
