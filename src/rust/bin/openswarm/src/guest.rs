//! `openswarm guest build`: the agents' guest image for `run --on docker`, built with Docker alone.
//! The guest binaries (`swarm-init`, `swarm`) compile in a pinned `rust:1.94.1-alpine` container
//! for this machine's architecture (Alpine's own target is musl, so they link statically with no
//! cross toolchain), from the source this binary carries (its git bundle) or from the checkout
//! `OPENSWARM_DEV_ROOT` names; `scripts/build-guest.sh` from that same source then builds the image
//! around them. On aarch64, nanocodex (no upstream Linux aarch64 asset) comes from `--nanocodex`,
//! or from the repository's `guest-deps-nanocodex-30b36413` release through `gh`, and is checked
//! against the Dockerfile's sha256 pin; without it the image runs scripted and mock agents only,
//! and the build says so.

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{anyhow, bail, Context as _, Result};

/// The builder image, by its multi-arch index digest (2026-10-15).
pub const BUILDER: &str =
    "rust:1.94.1-alpine@sha256:77237dd363a0b127bb5ef532c2d64c0deb380b738e43a9c4bdac73398d6d0a08";
/// The release that carries the pinned aarch64 nanocodex, and its asset.
pub const NANOCODEX_RELEASE: (&str, &str, &str) =
    ("dmarzzz/OpenSwarm", "guest-deps-nanocodex-30b36413", "nanocodex-aarch64-unknown-linux-musl");
/// `NANOCODEX_ARM64_SHA256` in `src/rust/guest/Dockerfile`.
pub const NANOCODEX_ARM64_SHA256: &str =
    "89d67098eb28ab8a4ab6807e213c615179f6d8bd7670ae50c89e9b24d8591a31";

/// What `guest build` takes.
#[derive(Debug, Clone)]
pub struct Opts {
    pub tag: String,
    pub nanocodex: Option<PathBuf>,
}

fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "aarch64",
        _ => "x86_64",
    }
}

fn run(cmd: &mut Command, what: &str) -> Result<()> {
    let st = cmd.stdin(Stdio::null()).status().with_context(|| what.to_string())?;
    if !st.success() {
        bail!("{what} failed ({st})");
    }
    Ok(())
}

/// The repository root to build from: the checkout, or the carried bundle cloned under the cache.
fn source() -> Result<PathBuf> {
    if let Some(rust) = crate::run::repo() {
        return rust
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .ok_or_else(|| anyhow!("OPENSWARM_DEV_ROOT has no repository above it"));
    }
    let bundle = crate::support::source_bundle()?
        .ok_or_else(|| anyhow!("this binary carries no source bundle (built outside git)"))?;
    let dir = crate::support::cache_dir()?.join("guest-src").join(crate::support::COMMIT);
    if !dir.join("src/rust/Cargo.toml").is_file() {
        let _ = std::fs::remove_dir_all(&dir);
        run(
            Command::new("git").args(["clone", "--quiet"]).arg(&bundle).arg(&dir),
            "git clone of the carried source",
        )?;
        run(
            Command::new("git").arg("-C").arg(&dir).args([
                "checkout",
                "--quiet",
                crate::support::COMMIT,
            ]),
            "git checkout",
        )?;
    }
    Ok(dir)
}

fn sha256_file(p: &Path) -> Result<String> {
    Ok(crate::cas::digest(&std::fs::read(p).with_context(|| p.display().to_string())?))
}

/// The pinned aarch64 nanocodex: given, cached, or downloaded with `gh`; `None` when unavailable.
fn nanocodex(given: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(p) = given {
        let got = sha256_file(p)?;
        if got != NANOCODEX_ARM64_SHA256 {
            bail!("{} hashes to {got}, not the pinned {NANOCODEX_ARM64_SHA256}", p.display());
        }
        return Ok(Some(p.to_path_buf()));
    }
    let dir = crate::support::cache_dir()?.join("guest-deps");
    std::fs::create_dir_all(&dir)?;
    let (repo, tag, asset) = NANOCODEX_RELEASE;
    let path = dir.join(asset);
    if path.is_file() && sha256_file(&path)? == NANOCODEX_ARM64_SHA256 {
        return Ok(Some(path));
    }
    let _ = std::fs::remove_file(&path);
    let gh = Command::new("gh")
        .args(["release", "download", tag, "--repo", repo, "--pattern", asset, "--dir"])
        .arg(&dir)
        .stdin(Stdio::null())
        .status();
    if !gh.is_ok_and(|s| s.success()) || !path.is_file() {
        eprintln!(
            "guest: no nanocodex for aarch64 (`gh release download {tag} --repo {repo}` did not work; \
             --nanocodex PATH gives one): the image runs scripted and mock agents only"
        );
        return Ok(None);
    }
    let got = sha256_file(&path)?;
    if got != NANOCODEX_ARM64_SHA256 {
        let _ = std::fs::remove_file(&path);
        bail!("the downloaded nanocodex hashes to {got}, not the pinned {NANOCODEX_ARM64_SHA256}");
    }
    Ok(Some(path))
}

/// Build it; prints the build script's `<tag> <manifest digest> <launches digest>` line.
pub fn build(o: &Opts) -> Result<i32> {
    crate::worldbox::ready(BUILDER)?;
    let src = source()?;
    let arch = arch();
    let cache = crate::support::cache_dir()?.join("guest-target");
    let target = cache.join(arch);
    std::fs::create_dir_all(&target)?;
    eprintln!(
        "guest: compiling swarm-init and swarm for {arch} in {} ...",
        BUILDER.split('@').next().unwrap_or(BUILDER)
    );
    let t0 = std::time::Instant::now();
    run(
        Command::new("docker")
            .args(["run", "--rm"])
            .arg("-v")
            .arg(format!("{}:/src:ro", src.display()))
            .arg("-v")
            .arg(format!("{}:/target", target.display()))
            .args(["-v", "openswarm-cargo-registry:/usr/local/cargo/registry"])
            .args(["-e", "CARGO_TARGET_DIR=/target", "-w", "/src/src/rust", BUILDER])
            .args(["cargo", "build", "--locked", "--release", "-p", "swarm-init", "-p", "swarm"]),
        "the guest binaries' build",
    )?;
    // build-guest.sh reads them under <target>/<arch>-unknown-linux-musl/release
    let layout = cache.join(format!("{arch}-layout"));
    let rel = layout.join(format!("{arch}-unknown-linux-musl/release"));
    std::fs::create_dir_all(&rel)?;
    for b in ["swarm-init", "swarm"] {
        std::fs::copy(target.join("release").join(b), rel.join(b))
            .with_context(|| format!("the built {b}"))?;
    }
    eprintln!(
        "guest: binaries in {:.0} s; building the image {} ...",
        t0.elapsed().as_secs_f64(),
        o.tag
    );
    let mut script = Command::new("bash");
    script
        .arg(src.join("src/rust/scripts/build-guest.sh"))
        .args([arch, &o.tag])
        .env("CARGO_TARGET_DIR", &layout)
        .env("BUILDER", "docker")
        .env("OUT", cache.join("image"));
    let mut agents = "nanocodex, scripted and mock agents";
    if arch == "aarch64" {
        match nanocodex(o.nanocodex.as_deref())? {
            Some(n) => {
                script.env("NANOCODEX_ARM64", n);
            }
            None => agents = "scripted and mock agents only (no nanocodex)",
        }
    }
    run(&mut script, "scripts/build-guest.sh")?;
    eprintln!(
        "guest: {} ready in {:.0} s: {agents}; `openswarm run --on docker` uses it",
        o.tag,
        t0.elapsed().as_secs_f64()
    );
    Ok(0)
}
