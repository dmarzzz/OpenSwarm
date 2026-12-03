//! A streaming, deterministic POSIX ustar writer for the archive bundle (ADR-0006, #8 A2). Every
//! member is a regular file with mode 0644, uid and gid 0, no user names, and one mtime (the run's
//! seal time), so the same members in the same order always give the same bytes. Members are
//! copied through in 64 KiB chunks and digested on the way: nothing is held whole, and there is
//! no size cap. A member of 8 GiB or more gets the GNU base-256 size field, which bsdtar and GNU
//! tar both read. The archive ends at exactly the two zero end-of-archive blocks, with no record
//! padding after them (bsdtar refuses padding past the end marker).

use std::io::{self, Read, Write};

use sha2::{Digest as _, Sha256};

/// A tar block.
pub const BLOCK: usize = 512;

/// One written member, for the bundle's table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub name: String,
    pub size: u64,
    /// `sha256:<hex>` over the member's bytes.
    pub sha256: String,
}

/// A tar being written to `w`.
pub struct TarWriter<W: Write> {
    w: W,
    mtime: u64,
    members: Vec<Member>,
    written: u64,
}

impl<W: Write> TarWriter<W> {
    /// A writer whose every member carries `mtime` (unix seconds).
    pub fn new(w: W, mtime: u64) -> TarWriter<W> {
        TarWriter { w, mtime, members: Vec::new(), written: 0 }
    }

    /// The members written so far, in order.
    pub fn members(&self) -> &[Member] {
        &self.members
    }

    /// Tar bytes written so far (headers, bodies and padding).
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Add `data` as member `name`.
    pub fn add_bytes(&mut self, name: &str, data: &[u8]) -> io::Result<&Member> {
        self.add(name, data.len() as u64, &mut io::Cursor::new(data))
    }

    /// Add member `name` of exactly `size` bytes, read from `r`. A reader that ends early or runs
    /// long is an error (`UnexpectedEof` or `InvalidData`): the header already states the size.
    pub fn add(&mut self, name: &str, size: u64, r: &mut impl Read) -> io::Result<&Member> {
        let header = header(name, size, self.mtime).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("{name}: not a ustar member name"))
        })?;
        self.w.write_all(&header)?;
        self.written += BLOCK as u64;
        let mut hasher = Sha256::new();
        let mut left = size;
        let mut buf = vec![0u8; 64 << 10];
        while left > 0 {
            let want = buf.len().min(left as usize);
            let n = r.read(&mut buf[..want])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("{name}: {left} bytes short of its stated size {size}"),
                ));
            }
            self.w.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            left -= n as u64;
        }
        if r.read(&mut buf[..1])? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{name}: longer than its stated size {size}"),
            ));
        }
        let pad = (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64;
        if pad > 0 {
            self.w.write_all(&[0u8; BLOCK][..pad as usize])?;
        }
        self.written += size + pad;
        self.members.push(Member {
            name: name.to_string(),
            size,
            sha256: format!("sha256:{}", hex::encode(hasher.finalize())),
        });
        Ok(self.members.last().expect("just pushed"))
    }

    /// Write the two zero end-of-archive blocks and give the writer back. Nothing follows them.
    pub fn finish(mut self) -> io::Result<(W, Vec<Member>)> {
        self.w.write_all(&[0u8; 2 * BLOCK])?;
        self.written += 2 * BLOCK as u64;
        self.w.flush()?;
        Ok((self.w, self.members))
    }
}

/// The ustar header for a regular file of `size` bytes, or `None` when `name` does not fit the
/// name and prefix fields. The size is octal below 8 GiB and GNU base-256 (high bit set) from
/// there on.
pub fn header(name: &str, size: u64, mtime: u64) -> Option<[u8; BLOCK]> {
    let (prefix, base) = split_name(name)?;
    let mut h = [0u8; BLOCK];
    h[..base.len()].copy_from_slice(base.as_bytes());
    octal(&mut h[100..108], 0o644);
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    if size < 1 << 33 {
        octal(&mut h[124..136], size);
    } else {
        h[124] = 0x80;
        h[128..136].copy_from_slice(&size.to_be_bytes());
    }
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
/// of at most 155 and a name of at most 100. `None` when neither fits, or the name is not ASCII.
pub fn split_name(name: &str) -> Option<(&str, &str)> {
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

/// Read a tar back: `(name, data)` per member, checking each header's checksum and that the
/// archive ends at exactly two zero blocks. For tests and the bundle's own self-check.
pub fn untar(b: &[u8]) -> io::Result<Vec<(String, Vec<u8>)>> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
    let mut out = Vec::new();
    let mut at = 0;
    while at + BLOCK <= b.len() && b[at..at + BLOCK].iter().any(|&x| x != 0) {
        let h = &b[at..at + BLOCK];
        let field = |r: std::ops::Range<usize>| {
            String::from_utf8_lossy(&h[r]).trim_end_matches(['\0', ' ']).to_string()
        };
        let mut hh = h.to_vec();
        hh[148..156].fill(b' ');
        let sum: u32 = hh.iter().map(|&x| u32::from(x)).sum();
        if u32::from_str_radix(&field(148..154), 8).ok() != Some(sum) {
            return Err(bad("a header checksum does not match"));
        }
        if &h[257..263] != b"ustar\0" {
            return Err(bad("not a ustar header"));
        }
        let size = if h[124] & 0x80 != 0 {
            u64::from_be_bytes(h[128..136].try_into().expect("8 bytes"))
        } else {
            u64::from_str_radix(&field(124..135), 8).map_err(|_| bad("a size is not octal"))?
        } as usize;
        let (prefix, name) = (field(345..500), field(0..100));
        let name = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
        let end = at + BLOCK + size;
        if end > b.len() {
            return Err(bad("a member runs past the end"));
        }
        out.push((name, b[at + BLOCK..end].to_vec()));
        at += BLOCK + size.div_ceil(BLOCK) * BLOCK;
    }
    if b.len() != at + 2 * BLOCK || b[at..].iter().any(|&x| x != 0) {
        return Err(bad("the archive does not end at exactly two zero blocks"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn members_round_trip_and_the_archive_ends_at_two_zero_blocks() {
        let mut t = TarWriter::new(Vec::new(), 1_792_161_000);
        t.add_bytes("a.json", b"{}\n").unwrap();
        let long = format!("{}/{}", "d".repeat(120), "f".repeat(90));
        t.add_bytes(&long, &[7u8; 513]).unwrap();
        let m = t.add("empty", 0, &mut io::empty()).unwrap().clone();
        assert_eq!(m.size, 0);
        let (bytes, members) = t.finish().unwrap();
        assert_eq!(bytes.len() % BLOCK, 0);
        assert_eq!(bytes.len(), BLOCK + BLOCK + BLOCK + 2 * BLOCK + BLOCK + 2 * BLOCK);
        let back = untar(&bytes).unwrap();
        assert_eq!(back.len(), 3);
        assert_eq!(back[0], ("a.json".to_string(), b"{}\n".to_vec()));
        assert_eq!(back[1].0, long);
        assert_eq!(back[1].1, vec![7u8; 513]);
        assert_eq!(members[0].sha256, format!("sha256:{}", hex::encode(Sha256::digest(b"{}\n"))));
        // the header: mode 0644, uid and gid 0, the mtime, no user names
        let h = &bytes[..BLOCK];
        assert_eq!(&h[100..108], b"0000644\0");
        assert_eq!(&h[108..116], b"0000000\0");
        assert_eq!(&h[116..124], b"0000000\0");
        assert_eq!(&h[136..148], format!("{:011o}\0", 1_792_161_000).as_bytes());
        assert!(h[265..297].iter().all(|&b| b == 0) && h[297..329].iter().all(|&b| b == 0));
        // padding past the end marker is refused, as bsdtar refuses it
        let mut padded = bytes.clone();
        padded.extend_from_slice(&[0u8; BLOCK]);
        assert!(untar(&padded).is_err());
        // the same members twice give the same bytes
        let mut t2 = TarWriter::new(Vec::new(), 1_792_161_000);
        t2.add_bytes("a.json", b"{}\n").unwrap();
        t2.add_bytes(&long, &[7u8; 513]).unwrap();
        t2.add("empty", 0, &mut io::empty()).unwrap();
        assert_eq!(t2.finish().unwrap().0, bytes);
    }

    #[test]
    fn a_reader_of_the_wrong_length_is_an_error_and_large_sizes_use_base_256() {
        let mut t = TarWriter::new(Vec::new(), 0);
        let short = t.add("s", 4, &mut io::Cursor::new(b"ab"));
        assert_eq!(short.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        let mut t = TarWriter::new(Vec::new(), 0);
        let long = t.add("l", 2, &mut io::Cursor::new(b"abc"));
        assert_eq!(long.unwrap_err().kind(), io::ErrorKind::InvalidData);
        let h = header("big", 1 << 40, 0).unwrap();
        assert_eq!(h[124], 0x80);
        assert_eq!(u64::from_be_bytes(h[128..136].try_into().unwrap()), 1 << 40);
        assert!(header(&"x".repeat(300), 0, 0).is_none());
        assert!(header("é", 0, 0).is_none());
    }
}
