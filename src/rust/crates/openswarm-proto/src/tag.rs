//! The edge's identity tag: hex HMAC-SHA256 over `"{agent}\n{request}"` with the run's edge secret
//! (SPEC §3.2). The edge signs; the world server and the gateway verify, in constant time.

use std::{io::Read as _, path::Path};

use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// The secret file's largest accepted size, in bytes.
pub const MAX_SECRET_FILE_BYTES: u64 = 4096;
/// The shortest accepted secret, in bytes, after trimming.
pub const MIN_SECRET_BYTES: usize = 16;

/// Read the run's edge secret, the one contract the edge, the world server and the gateway share: a
/// regular file of at most 4096 bytes whose content, with surrounding ASCII whitespace removed, is
/// the key; at least 16 bytes of it. A trailing newline therefore never changes the tag.
pub fn read_secret(path: &Path) -> Result<Vec<u8>, String> {
    let name = path.display();
    let file = std::fs::File::open(path).map_err(|e| format!("edge secret file {name}: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("edge secret file {name}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("edge secret file {name}: not a regular file"));
    }
    let mut raw = Vec::new();
    file.take(MAX_SECRET_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("edge secret file {name}: {e}"))?;
    if raw.len() as u64 > MAX_SECRET_FILE_BYTES {
        return Err(format!("edge secret file {name}: larger than {MAX_SECRET_FILE_BYTES} bytes"));
    }
    let secret = raw.trim_ascii();
    if secret.len() < MIN_SECRET_BYTES {
        return Err(format!("edge secret file {name}: shorter than {MIN_SECRET_BYTES} bytes"));
    }
    Ok(secret.to_vec())
}

/// The tag for one request.
pub fn sign(secret: &[u8], agent: &str, request: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(agent.as_bytes());
    mac.update(b"\n");
    mac.update(request.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Whether `tag` is the right tag for (agent, request); constant time in the tag's content.
pub fn verify(secret: &[u8], agent: &str, request: &str, tag: &str) -> bool {
    let Ok(bytes) = hex::decode(tag) else { return false };
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(agent.as_bytes());
    mac.update(b"\n");
    mac.update(request.as_bytes());
    mac.verify_slice(&bytes).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_then_verify() {
        let t = sign(b"secret", "agent-1", "agent-1-7");
        assert!(verify(b"secret", "agent-1", "agent-1-7", &t));
        assert!(!verify(b"secret", "agent-2", "agent-1-7", &t));
        assert!(!verify(b"other", "agent-1", "agent-1-7", &t));
        assert!(!verify(b"secret", "agent-1", "agent-1-7", "zz"));
    }

    #[test]
    fn read_secret_trims_and_bounds() {
        let dir = std::env::temp_dir().join(format!("openswarm-tag-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("s");
        std::fs::write(&f, "  0123456789abcdef\n").unwrap();
        assert_eq!(read_secret(&f).unwrap(), b"0123456789abcdef");
        std::fs::write(&f, "0123456789abcde\n").unwrap();
        assert!(read_secret(&f).unwrap_err().contains("shorter than 16 bytes"));
        std::fs::write(&f, vec![b'a'; 4097]).unwrap();
        assert!(read_secret(&f).unwrap_err().contains("larger than 4096 bytes"));
        std::fs::write(&f, vec![b'a'; 4096]).unwrap();
        assert_eq!(read_secret(&f).unwrap().len(), 4096);
        assert!(read_secret(&dir).unwrap_err().contains("not a regular file"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
