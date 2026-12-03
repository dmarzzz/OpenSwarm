use std::{
    path::{Path, PathBuf},
    process::Command,
};

use sha2::{Digest, Sha256};

fn git(directory: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git").current_dir(directory).args(args).output().ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn source_files(directory: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).expect("read build sources") {
        let entry = entry.expect("read source entry");
        let path = entry.path();
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some("target" | ".venv" | "__pycache__" | ".pytest_cache" | ".ruff_cache" | "output")
        ) {
            continue;
        }
        let kind = entry.file_type().expect("source file type");
        assert!(!kind.is_symlink(), "build sources must not contain symlinks: {}", path.display());
        if kind.is_dir() {
            source_files(&path, files);
        } else if kind.is_file() &&
            !matches!(path.extension().and_then(|s| s.to_str()), Some("pyc" | "pyo"))
        {
            files.push(path);
        }
    }
}

fn main() {
    let package =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo manifest directory"));
    let workspace = package.join("../..").canonicalize().expect("Rust workspace");
    let commit = git(&workspace, &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=OPENSWARM_COMMIT={commit}");
    // The kit source id, as src/host/oswhost/workflow.py `kit_source` computes it: sha256 over
    // `<path>=<object id>` lines for the paths src/host/worker/kit-source-paths lists at HEAD (the
    // one list; `-` for a path absent there). Empty without git.
    let list = workspace.join("../../src/host/worker/kit-source-paths");
    println!("cargo:rerun-if-changed={}", list.display());
    let kit_source = if commit.len() == 40 {
        let listed = git(&workspace, &["show", "HEAD:src/host/worker/kit-source-paths"])
            .or_else(|| std::fs::read_to_string(&list).ok())
            .unwrap_or_default();
        let paths: Vec<&str> = listed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        let lines: String = paths
            .iter()
            .map(|path| {
                let id = git(&workspace, &["rev-parse", "-q", "--verify", &format!("HEAD:{path}")])
                    .unwrap_or_else(|| "-".into());
                format!("{path}={id}\n")
            })
            .collect();
        let mut h = Sha256::new();
        h.update(lines.as_bytes());
        format!("{:x}", h.finalize())
    } else {
        String::new()
    };
    println!("cargo:rustc-env=OPENSWARM_KIT_SOURCE={kit_source}");
    // `--git-path` resolves both ordinary checkouts and linked worktrees.
    for name in [
        Some("HEAD".to_owned()),
        Some("packed-refs".to_owned()),
        git(&workspace, &["symbolic-ref", "-q", "HEAD"]),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(path) = git(&workspace, &["rev-parse", "--git-path", &name]) {
            let path = PathBuf::from(path);
            let path = if path.is_absolute() { path } else { workspace.join(path) };
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
    let mut files = Vec::new();
    source_files(&workspace, &mut files);
    files.sort();
    let mut digest = Sha256::new();
    for path in files {
        let relative = path.strip_prefix(&workspace).expect("workspace source");
        digest.update(relative.to_string_lossy().as_bytes());
        digest.update(b"\0");
        digest.update(std::fs::read(&path).expect("read build source"));
        digest.update(b"\0");
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!("cargo:rerun-if-changed={}", workspace.display());
    println!("cargo:rustc-env=OPENSWARM_SOURCE_SHA256={:x}", digest.finalize());
    println!("cargo:rustc-env=OPENSWARM_DONOR_COMMIT=146fd68fe3ccb7b07bfd5cb4513556a89a314616");
    support(&workspace, &commit);
}

/// The source tree an installed binary carries (`src/rust/bin/openswarm/src/support.rs`): the host
/// workflow (`src/host`, `src/native*`), the catalog worlds (`src/worlds`), the world SDK
/// (`py/openswarm`) and the viewer `view` serves (`src/viewer`), packed into
/// `$OUT_DIR/support.bin`; and `$OUT_DIR/source.bundle`, a git bundle of the commit this binary is
/// built from, which `run --on` sends to the host that builds the kit.
/// Without git (a Nix build), the bundle is empty and `run --on` needs a kit already on the host.
/// What `support.bin` carries, relative to the repository.
const SUPPORT_DIRS: [&str; 8] = [
    "src/host",
    "src/native",
    "src/native-fixture",
    "src/native-lifecycle-diagnostics",
    "src/worlds",
    "src/rust/py/openswarm/src/openswarm",
    "src/rust/py/openswarm/pyproject.toml",
    "src/viewer",
];

fn support(workspace: &Path, commit: &str) {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let repo = workspace.join("../..").canonicalize().expect("repository root");
    // the tracked files only (a developer's untracked .env or stray key never ships); the walk only
    // without git
    let mut files = match tracked(&repo, &SUPPORT_DIRS) {
        Some(files) => files,
        None => {
            let mut files = Vec::new();
            for rel in SUPPORT_DIRS {
                let p = repo.join(rel);
                if p.is_dir() {
                    source_files(&p, &mut files);
                } else if p.is_file() {
                    files.push(p);
                }
            }
            files
        }
    };
    files.retain(|p| {
        let rel = p.strip_prefix(&repo).expect("support file under the repository");
        !rel.components().any(|c| matches!(c.as_os_str().to_str(), Some("tests" | "__pycache__"))) &&
            !matches!(p.extension().and_then(|e| e.to_str()), Some("pyc" | "pyo"))
    });
    files.sort();
    let mut packed = Vec::new();
    for path in &files {
        // paths relative to the repository: the SDK stays at src/rust/py/openswarm
        let rel = path.strip_prefix(&repo).expect("support file under the repository");
        let rel = rel.to_string_lossy().into_owned();
        let data = std::fs::read(path).expect("read support file");
        packed.extend_from_slice(&(rel.len() as u32).to_le_bytes());
        packed.extend_from_slice(rel.as_bytes());
        packed.extend_from_slice(&(data.len() as u64).to_le_bytes());
        packed.extend_from_slice(&data);
        println!("cargo:rerun-if-changed={}", path.display());
    }
    for rel in SUPPORT_DIRS {
        println!("cargo:rerun-if-changed={}", repo.join(rel).display());
    }
    std::fs::write(out.join("support.bin"), &packed).expect("write support.bin");
    println!("cargo:rustc-env=OPENSWARM_SUPPORT_SHA256={:x}", Sha256::digest(&packed));

    let bundle = out.join("source.bundle");
    let _ = std::fs::remove_file(&bundle);
    // A kit build (src/host/worker/build_kit.sh) embeds no bundle, as a Nix build does: nothing on
    // a run host reads it (only `run --on` and `guest` on a controller do), and its bytes followed
    // the build clone's packing: `git bundle create` reuses the uploaded bundle's deltas, so a bake
    // and a run host built commit 5af8ab8 into `openswarm` artifacts and kit digests that differed
    // (2026-10-17). Without it the kit's digest does not depend on git's packing or version.
    println!("cargo:rerun-if-env-changed=OPENSWARM_NO_SOURCE_BUNDLE");
    let wanted = std::env::var_os("OPENSWARM_NO_SOURCE_BUNDLE").is_none_or(|v| v != "1");
    let created = wanted &&
        commit.len() == 40 &&
        git(workspace, &["bundle", "create", &bundle.to_string_lossy(), "HEAD"]).is_some();
    let made = created && bundle.is_file();
    if !made {
        std::fs::write(&bundle, b"").expect("write empty source.bundle");
    }
    let bytes = std::fs::read(&bundle).expect("read source.bundle");
    println!("cargo:rustc-env=OPENSWARM_SOURCE_BUNDLE_SHA256={:x}", Sha256::digest(&bytes));
    let dirty = git(workspace, &["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|s| !s.is_empty());
    println!("cargo:rustc-env=OPENSWARM_SOURCE_DIRTY={dirty}");
}

/// `git ls-files` under `dirs` (files that exist), or `None` without git.
fn tracked(repo: &Path, dirs: &[&str]) -> Option<Vec<PathBuf>> {
    let out = Command::new("git")
        .current_dir(repo)
        .args(["ls-files", "-z", "--"])
        .args(dirs)
        .output()
        .ok()?;
    if !out.status.success() || out.stdout.is_empty() {
        return None;
    }
    Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| repo.join(String::from_utf8_lossy(s).as_ref()))
            .filter(|p| p.is_file())
            .collect(),
    )
}
