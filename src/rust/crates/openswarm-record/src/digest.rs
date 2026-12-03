//! sha256 digests for `manifest.json`: of a file, of a tree of source files, of every record file
//! in a run.

use std::{collections::BTreeMap, io::Read, path::Path};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

/// `sha256:<hex>` of a file's bytes.
pub fn file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path).with_context(|| format!("{}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("sha256:{}", hex::encode(h.finalize())))
}

/// `sha256:<hex>` over the files under `root` whose names end in `ext`, in path order: each file
/// contributes its path relative to `root`, a NUL, its sha256, a newline. Also how many files that
/// was.
pub fn tree(root: &Path, ext: &str) -> Result<(String, usize)> {
    let mut list = Vec::new();
    walk(root, root, ext, &mut list)?;
    list.sort();
    let mut h = Sha256::new();
    for (rel, path) in &list {
        h.update(rel.as_bytes());
        h.update([0]);
        h.update(file(path)?.as_bytes());
        h.update(b"\n");
    }
    Ok((format!("sha256:{}", hex::encode(h.finalize())), list.len()))
}

fn walk(
    root: &Path,
    dir: &Path,
    ext: &str,
    out: &mut Vec<(String, std::path::PathBuf)>,
) -> Result<()> {
    for e in std::fs::read_dir(dir).with_context(|| format!("{}", dir.display()))? {
        let e = e?;
        let t = e.file_type()?;
        let p = e.path();
        if t.is_dir() && e.file_name() != "__pycache__" {
            walk(root, &p, ext, out)?;
        } else if t.is_file() && p.to_string_lossy().ends_with(ext) {
            let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().into_owned();
            out.push((rel, p));
        }
    }
    Ok(())
}

/// The sha256 of every regular file in the run directory (recursively, by relative path) except
/// `skip`.
pub fn run_files(run: &Path, skip: &[&str]) -> Result<BTreeMap<String, String>> {
    let mut list = Vec::new();
    walk(run, run, "", &mut list)?;
    let mut out = BTreeMap::new();
    for (rel, path) in list {
        if !skip.contains(&rel.as_str()) {
            out.insert(rel, file(&path)?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests() {
        let dir = std::env::temp_dir().join(format!("osr-digest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("a/__pycache__")).unwrap();
        std::fs::write(dir.join("a/x.py"), "x").unwrap();
        std::fs::write(dir.join("a/__pycache__/x.pyc"), "c").unwrap();
        std::fs::write(dir.join("b.txt"), "").unwrap();
        assert_eq!(
            file(&dir.join("b.txt")).unwrap(),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let (d, n) = tree(&dir, ".py").unwrap();
        assert_eq!(n, 1);
        std::fs::write(dir.join("a/x.py"), "y").unwrap();
        assert_ne!(tree(&dir, ".py").unwrap().0, d);
        let all = run_files(&dir, &["b.txt"]).unwrap();
        assert_eq!(all.keys().collect::<Vec<_>>(), ["a/x.py"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
