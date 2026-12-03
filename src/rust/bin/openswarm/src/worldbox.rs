//! A world program in a Docker container, for `play` on a laptop: your own world's code runs
//! with no network, a read-only root, no capabilities, an unprivileged uid and capped memory,
//! CPU and processes, and talks to the engine only over its stdin and stdout, the way a world
//! guest does on a native host (`src/docs/RUST_WORLD_GUESTS.md`). It is a development sandbox on
//! a shared kernel, not the native profile's isolation, and `play` says so.
//!
//! The image is a stock Python pinned by digest (the SDK has no dependencies); the SDK this
//! binary runs with and the world's directory are mounted read-only. `OPENSWARM_WORLD_IMAGE`
//! names another image (it must provide `python3` >= 3.11 with an empty `openswarm` slot at
//! `openswarm_record::world::CONTAINER_SDK`).

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{anyhow, bail, Context as _, Result};

/// Where the world's directory is mounted.
pub const WORLD_MOUNT: &str = openswarm_record::world::CONTAINER_WORLD;

/// One world, ready to start in a container.
#[derive(Debug, Clone)]
pub struct WorldBox {
    pub image: String,
    /// The `openswarm` package directory to mount at `openswarm_record::world::CONTAINER_SDK`.
    pub sdk: PathBuf,
    /// The host directory mounted at [`WORLD_MOUNT`].
    pub dir: PathBuf,
    /// The world host's arguments inside the container (after `-m openswarm.host`).
    pub args: Vec<String>,
}

impl WorldBox {
    /// A world file (`dir/file.py:Class`, the legacy positional form the host still takes for a
    /// development world) with its directory mounted, so sibling modules import as they do on
    /// the host.
    pub fn for_file(sdk: &Path, file: &Path, class: &str) -> Result<WorldBox> {
        let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else {
            bail!("world file {} has no directory", file.display());
        };
        Ok(WorldBox {
            image: image(),
            sdk: sdk.to_path_buf(),
            dir: dir.to_path_buf(),
            args: vec![format!("{WORLD_MOUNT}/{}:{class}", name.to_string_lossy())],
        })
    }

    /// A packed bundle directory (`bundle.json` inside), the form a world guest runs.
    pub fn for_bundle(sdk: &Path, dir: &Path, entry: &str) -> WorldBox {
        WorldBox {
            image: image(),
            sdk: sdk.to_path_buf(),
            dir: dir.to_path_buf(),
            args: vec!["--bundle".into(), WORLD_MOUNT.into(), "--entry".into(), entry.into()],
        }
    }

    /// The `docker run` command for one game under `hash_seed`; `name` (empty: none) names the
    /// container. A run's command carries no name: its replay runs the same command again.
    pub fn argv(&self, hash_seed: u32, name: &str) -> Vec<String> {
        openswarm_record::world::container_argv(
            &self.image,
            &self.sdk,
            &self.dir,
            &self.args,
            hash_seed,
            name,
            "openswarm.play=1",
        )
    }
}

/// The `openswarm` package directory of the SDK these hosts run (a checkout's or the carried one).
pub fn sdk_of(hosts: &openswarm_record::world::Hosts) -> Option<PathBuf> {
    openswarm_record::world::sdk_package(hosts)
}

/// The world in `dir` is a catalog world byte for byte: its packed bundle's digest is a catalog
/// pin (a lab project's copy, unedited). Those are the pinned sources `play` runs on the host.
pub fn catalog_copy_of(dir: &Path, catalog: Option<&crate::catalog::Catalog>) -> Option<String> {
    let c = catalog?;
    let packed = crate::project::pack(dir).ok()?;
    let digest = crate::cas::digest(&packed.raw);
    c.worlds
        .iter()
        .find(|(_, w)| w.bundle.as_deref() == Some(digest.as_str()))
        .map(|(k, _)| k.clone())
}

/// A typed world (a `manifest.json` beside its file) as its packed bundle unpacked in the content
/// store, the bytes a world guest gets: its sibling modules import, and a code mod comes flattened
/// with its base (the mod's own file imports a base that is not beside it). `None` for a lone
/// untyped file, which runs by the development form.
pub fn bundled_target(name: &str, base: &Path) -> Result<Option<String>> {
    let Some((file, _)) = name.rsplit_once(':') else { return Ok(None) };
    let Some(dir) = base.join(file).parent().map(Path::to_path_buf) else { return Ok(None) };
    if !dir.join("manifest.json").is_file() {
        return Ok(None);
    }
    let packed = crate::project::pack(&dir)?;
    let digest = crate::cas::digest(&packed.raw);
    crate::cas::put(&packed.raw)
        .context("a world runs from the content store: set HOME or OPENSWARM_CAS")?;
    let (bdir, entry) = crate::cas::unpack_bundle(&digest)?;
    let (module, class) = entry.split_once(':').ok_or_else(|| anyhow!("bundle entry {entry:?}"))?;
    Ok(Some(format!("{}/{module}.py:{class}", bdir.display())))
}

/// A run's world of your own in its container: `world.argv` (a host subprocess's command)
/// becomes the container's, under hash seed 0, with no container name; `via` becomes `docker`,
/// which the replay registry resolves by hashing the file again and building its own command.
pub fn box_run_world(
    world: &mut openswarm_record::world::WorldRecord,
    hosts: &openswarm_record::world::Hosts,
) -> Result<()> {
    let sdk =
        sdk_of(hosts).ok_or_else(|| anyhow!("no world SDK to mount into the world container"))?;
    ready(&image())?;
    world.argv = openswarm_record::world::container_file_argv(
        &sdk,
        &world.target,
        0,
        "",
        "openswarm.run=1",
    )?;
    world.via = "docker".into();
    Ok(())
}

fn image() -> String {
    openswarm_record::world::container_image()
}

/// Docker answers and the image is here (pulled once, with its progress on stderr).
pub fn ready(image: &str) -> Result<()> {
    let v = Command::new("docker")
        .args(["version", "--format", "{{.Server.Version}}"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| anyhow!("docker: {e}"))?;
    if !v.status.success() {
        bail!(
            "Docker is not running ({}): start Docker Desktop (or the daemon)",
            String::from_utf8_lossy(&v.stderr).trim()
        );
    }
    let have = Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Id}}", image])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !have {
        eprintln!("play: pulling the world image {image} (once)");
        let ok = Command::new("docker")
            .args(["pull", "--quiet", image])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            bail!("docker pull {image} failed");
        }
    }
    Ok(())
}

/// Force-remove these containers (best effort; `--rm` normally already did).
pub fn remove(names: &[String]) {
    if names.is_empty() {
        return;
    }
    let _ = Command::new("docker")
        .args(["rm", "-f"])
        .args(names)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_container_has_no_network_no_privilege_and_read_only_mounts() {
        let b = WorldBox::for_file(
            Path::new("/sdk/openswarm"),
            Path::new("/p/world/world.py"),
            "Claims",
        )
        .unwrap();
        let a = b.argv(1, "openswarm-play-1-a");
        let s = a.join(" ");
        for flag in [
            "--network none",
            "--read-only",
            "--cap-drop ALL",
            "no-new-privileges",
            "--user 65534:65534",
        ] {
            assert!(s.contains(flag), "{flag} missing: {s}");
        }
        assert!(
            s.contains(&format!("/sdk/openswarm:{}:ro", openswarm_record::world::CONTAINER_SDK)),
            "{s}"
        );
        assert!(s.contains(&format!("/p/world:{WORLD_MOUNT}:ro")), "{s}");
        assert!(s.contains("PYTHONHASHSEED=1"), "{s}");
        assert_eq!(a.last().unwrap(), "/world/world.py:Claims");
        let b =
            WorldBox::for_bundle(Path::new("/sdk/openswarm"), Path::new("/cas/w"), "world:Claims");
        assert!(b.argv(0, "n").ends_with(&[
            "--bundle".into(),
            "/world".into(),
            "--entry".into(),
            "world:Claims".into()
        ]));
    }
}
