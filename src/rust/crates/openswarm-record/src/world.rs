//! Where a world comes from, and the record of it (`world.json`): a built-in world (`market`,
//! `commons`, `echo`) or a `path/to/world.py:Class`, run as a world program by the Python SDK's
//! host, either from this repository through `uv` (dev) or as the installed `openswarm-world`.
//! Replay starts the program the same way.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

/// The built-in worlds (`openswarm.worlds.BUILTIN`).
pub const BUILTIN: &[&str] = &[
    "market",
    "commons",
    "echo",
    "sites",
    "jobs",
    "recall",
    "blackout",
    "relay",
    "assembly",
    "dispatch",
    "escrow",
    "audit",
    "quorum",
    "wildfire",
    "dossier",
    "lab-echo",
    "cooperbench",
];

/// `world.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorldRecord {
    /// What the spec named (`market`, `worlds/mine.py:Mine`).
    pub name: String,
    /// What the host loads: a built-in name or `<absolute path>.py:Class`.
    pub target: String,
    /// `dev` (this repository through `uv`) or `installed` (`openswarm-world` on `PATH`).
    pub via: String,
    /// The world program's command: argv, no shell.
    pub argv: Vec<String>,
    /// sha256 over the world's source: every `.py` under the SDK's `openswarm` package (the
    /// checkout's `src/openswarm` for `dev`, the installed package for `installed`;
    /// [`crate::digest::tree`], path order), the SDK's `param_schemas.json`, plus a world file
    /// and its typed sidecar when present. Historical SDKs without a schema retain their digest.
    pub source_sha256: String,
    /// How many files `source_sha256` covers.
    pub source_files: usize,
}

/// The two registered world recipes of a guest world (`RecipeDigest`s from `DESCRIBE`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestRecipes {
    /// The `world-live` recipe digest.
    pub live: String,
    /// The `world-replay` recipe digest.
    pub replay: String,
}

/// A guest profile `world.json` (RUST_WORLD_GUESTS.md §3d): `via: "guest"`, no `argv`. A built-in
/// world is identified by the image digest and its name; a bundle by `bundle_sha256` too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestWorldRecord {
    /// The world's name.
    pub name: String,
    /// Always `guest`.
    pub via: String,
    /// `builtin` or `bundle`.
    pub kind: String,
    /// The bundle document digest (64 lowercase hex); present exactly for `kind: bundle`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_sha256: Option<String>,
    /// The guest image digest.
    pub image_digest: String,
    /// The interpreter (`python_sha256` of the image's CPython).
    pub python: String,
    /// The SDK wheel digest (`Fact::World.sdk_sha256`).
    pub sdk_sha256: String,
    /// The two world recipes.
    pub recipe: GuestRecipes,
    /// The world source digest.
    pub source_sha256: String,
    /// The root-registered spec digest.
    pub spec_sha256: String,
}

/// What `world.json` (or the manifest's copy) records: a host program world (`via` `dev`,
/// `installed` or `native`) or a guest world (`via` `guest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedWorld {
    /// A host program or native world.
    Program(WorldRecord),
    /// A guest world.
    Guest(GuestWorldRecord),
}

impl RecordedWorld {
    /// Decode a document the strict reader already accepted (`file` names it in errors). The
    /// profile is `via`'s: `guest` refuses `argv` and needs every guest field; any other `via`
    /// refuses the guest fields (unknown to [`WorldRecord`]).
    pub fn from_doc(
        file: &'static str,
        doc: serde_json::Map<String, serde_json::Value>,
    ) -> Result<RecordedWorld, crate::error::RecordError> {
        use crate::error::RecordError;
        if doc.get("via").and_then(serde_json::Value::as_str) != Some("guest") {
            let w = serde_json::from_value(serde_json::Value::Object(doc))
                .map_err(|e| RecordError::invalid(file, e.to_string()))?;
            return Ok(RecordedWorld::Program(w));
        }
        if doc.contains_key("argv") {
            return Err(RecordError::field(
                file,
                None,
                None,
                "argv",
                "a guest world records no argv",
            ));
        }
        let w: GuestWorldRecord = serde_json::from_value(serde_json::Value::Object(doc))
            .map_err(|e| RecordError::invalid(file, e.to_string()))?;
        let hex64 = crate::strict::hex64;
        match (w.kind.as_str(), w.bundle_sha256.as_deref()) {
            ("builtin", None) => {}
            ("bundle", Some(b)) if hex64(b) => {}
            ("builtin", Some(_)) => {
                return Err(RecordError::field(
                    file,
                    None,
                    None,
                    "bundle_sha256",
                    "a built-in guest world has no bundle",
                ));
            }
            ("bundle", _) => {
                return Err(RecordError::field(
                    file,
                    None,
                    None,
                    "bundle_sha256",
                    "a bundle world needs its 64-hex bundle digest",
                ));
            }
            _ => {
                return Err(RecordError::field(
                    file,
                    None,
                    None,
                    "kind",
                    "kind is builtin or bundle",
                ))
            }
        }
        if w.name.is_empty() || w.name.len() > 120 {
            return Err(RecordError::field(file, None, None, "name", "1 to 120 characters"));
        }
        for (field, v) in [
            ("image_digest", &w.image_digest),
            ("python", &w.python),
            ("sdk_sha256", &w.sdk_sha256),
            ("recipe.live", &w.recipe.live),
            ("recipe.replay", &w.recipe.replay),
            ("source_sha256", &w.source_sha256),
            ("spec_sha256", &w.spec_sha256),
        ] {
            if !crate::strict::digest(v) {
                return Err(RecordError::field(
                    file,
                    None,
                    None,
                    field,
                    "a digest: sha256: and 64 lowercase hex, or the hex alone",
                ));
            }
        }
        Ok(RecordedWorld::Guest(w))
    }

    /// The world's name.
    pub fn name(&self) -> &str {
        match self {
            RecordedWorld::Program(w) => &w.name,
            RecordedWorld::Guest(w) => &w.name,
        }
    }
}

/// How to find the SDK: this repository (dev) when it has `py/openswarm`, else the SDK the
/// binary carries (`carried`), else the installed `openswarm-world`.
#[derive(Debug, Clone)]
pub struct Hosts {
    /// The repository root, when this binary runs from a checkout.
    pub repo: Option<PathBuf>,
    /// The import root of the SDK an installed binary carries (holds the `openswarm` package),
    /// run with the system's Python.
    pub carried: Option<PathBuf>,
    /// `PATH` lookups (`uv`, `openswarm-world`).
    pub which: fn(&str) -> Option<PathBuf>,
}

/// The world container's image: `python:3.12-slim` by its multi-arch index digest (2026-10-15), or
/// `OPENSWARM_WORLD_IMAGE` (an image with `python3` >= 3.11 and an empty slot at
/// [`CONTAINER_SDK`]).
pub const CONTAINER_IMAGE: &str =
    "python:3.12-slim@sha256:a6e34c598f2467ed0e9a8d349809fcd8b5c603269512df273a0bb1784edc11b1";
/// Where the SDK's `openswarm` package is mounted in the world container.
pub const CONTAINER_SDK: &str = "/usr/local/lib/python3.12/site-packages/openswarm";
/// Where the world's directory is mounted in the world container.
pub const CONTAINER_WORLD: &str = "/world";

/// [`CONTAINER_IMAGE`] unless `OPENSWARM_WORLD_IMAGE` names another.
pub fn container_image() -> String {
    std::env::var("OPENSWARM_WORLD_IMAGE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| CONTAINER_IMAGE.into())
}

/// `docker run` for a world program in a container: no network, a read-only root, no
/// capabilities, uid 65534, capped memory, CPU and processes; `sdk` (the `openswarm` package
/// directory) and `dir` (the world's) mounted read-only; stdin and stdout the only channel.
/// `args` follow `python3 -sPB -m openswarm.host`; `name` (empty: none) names the container and
/// `label` (`key=value`) labels it.
pub fn container_argv(
    image: &str,
    sdk: &Path,
    dir: &Path,
    args: &[String],
    hash_seed: u32,
    name: &str,
    label: &str,
) -> Vec<String> {
    // the absolute path: the record pins the program it ran by its bytes
    let docker = which("docker").map_or_else(|| "docker".to_string(), |p| p.display().to_string());
    let mut a: Vec<String> = vec![docker];
    a.extend(["run", "--rm", "-i"].map(String::from));
    if !name.is_empty() {
        a.extend(["--name".into(), name.into()]);
    }
    a.extend(["--label".into(), label.into()]);
    a.extend(
        [
            "--network",
            "none",
            "--read-only",
            "--tmpfs",
            "/tmp:size=64m,mode=1777",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--user",
            "65534:65534",
            "--memory",
            "512m",
            "--memory-swap",
            "512m",
            "--cpus",
            "1",
            "--pids-limit",
            "128",
            "--log-driver",
            "none",
        ]
        .map(String::from),
    );
    a.extend(["-e".into(), format!("PYTHONHASHSEED={hash_seed}")]);
    a.extend(["-v".into(), format!("{}:{CONTAINER_SDK}:ro", sdk.display())]);
    a.extend(["-v".into(), format!("{}:{CONTAINER_WORLD}:ro", dir.display())]);
    a.push(image.into());
    // -s no user site, -P no script directory, -B no bytecode (-I would ignore the hash seed)
    a.extend(["python3", "-sPB", "-m", "openswarm.host"].map(String::from));
    a.extend(args.iter().cloned());
    a
}

/// A world file `<abs dir>/<file>.py:Class` in its container: the directory mounted, the file
/// named as the host's development form takes it.
pub fn container_file_argv(
    sdk: &Path,
    target: &str,
    hash_seed: u32,
    name: &str,
    label: &str,
) -> Result<Vec<String>> {
    let Some((file, class)) = target.rsplit_once(':') else {
        bail!("world {target:?} has no class");
    };
    let file = Path::new(file);
    let (Some(dir), Some(base)) = (file.parent(), file.file_name()) else {
        bail!("world file {} has no directory", file.display());
    };
    // an unpacked bundle (`bundle.json` beside the file) runs as a world guest runs it, by its
    // manifest's entry, so its sibling modules import; a lone file by the development form
    let args = match std::fs::read(dir.join("bundle.json")) {
        Ok(raw) => {
            let doc: serde_json::Value = serde_json::from_slice(&raw)?;
            let Some(entry) = doc["manifest"]["entry"].as_str() else {
                bail!("{}/bundle.json has no manifest entry", dir.display());
            };
            vec![
                "--bundle".to_string(),
                CONTAINER_WORLD.to_string(),
                "--entry".to_string(),
                entry.to_string(),
            ]
        }
        Err(_) => vec![format!("{CONTAINER_WORLD}/{}:{class}", base.to_string_lossy())],
    };
    Ok(container_argv(&container_image(), sdk, dir, &args, hash_seed, name, label))
}

/// The `openswarm` package directory of the SDK these hosts run.
pub fn sdk_package(hosts: &Hosts) -> Option<PathBuf> {
    hosts
        .carried
        .as_ref()
        .map(|c| c.join("openswarm"))
        .or_else(|| hosts.repo.as_ref().map(|r| r.join("py/openswarm/src/openswarm")))
}

/// The first executable `name` on `PATH`.
pub fn which(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

impl Hosts {
    /// The repository when it holds the SDK, and `which` on `PATH`.
    pub fn new(repo: Option<PathBuf>) -> Hosts {
        let repo = repo.filter(|r| r.join("py/openswarm/pyproject.toml").is_file());
        Hosts { repo, carried: None, which }
    }

    /// The SDK at `sdk` (an import root holding `openswarm/`), run by `OPENSWARM_PYTHON` or
    /// `python3` from `PATH`.
    pub fn carried(sdk: Option<PathBuf>) -> Hosts {
        let carried = sdk.filter(|s| s.join("openswarm/host.py").is_file());
        Hosts { repo: None, carried, which }
    }
}

/// Resolve the spec's `world.name`. `base`: the spec's directory (a relative world file is relative
/// to it).
pub fn resolve(name: &str, base: &Path, hosts: &Hosts) -> Result<WorldRecord> {
    let target = if BUILTIN.contains(&name) {
        name.to_string()
    } else {
        let Some((file, class)) =
            name.rsplit_once(':').filter(|(f, c)| f.ends_with(".py") && !c.is_empty())
        else {
            bail!("world {name:?}: a built-in ({}) or path/to/world.py:Class", BUILTIN.join(", "));
        };
        if !class.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
            bail!("world {name:?}: {class:?} is not a Python class name");
        }
        let path = base.join(file);
        let path = path
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("world file {}: {e}", path.display()))?;
        if !path.is_file() {
            bail!("world file {} is not a file", path.display());
        }
        format!("{}:{class}", path.display())
    };
    let extra = target.rsplit_once(':').map(|(f, _)| PathBuf::from(f));
    if let Some(repo) = &hosts.repo {
        let Some(uv) = (hosts.which)("uv") else {
            bail!("world programs run through uv in a checkout: install uv (https://docs.astral.sh/uv/)");
        };
        let project = repo.join("py/openswarm");
        let argv = [
            uv.display().to_string(),
            "run".into(),
            "--frozen".into(),
            "--quiet".into(),
            "--project".into(),
            project.display().to_string(),
            "python".into(),
            // isolated, no bytecode: the checkout's src/ never gets a __pycache__ from a run or a
            // replay
            "-IB".into(),
            "-m".into(),
            "openswarm.host".into(),
            target.clone(),
        ];
        let (mut sha, mut n) = sdk_digest(&project.join("src/openswarm"))?;
        if let Some(f) = &extra {
            (sha, n) = combine(&sha, n, f)?;
            (sha, n) = optional_schema(&sha, n, &f.with_file_name("manifest.json"))?;
        }
        return Ok(WorldRecord {
            name: name.into(),
            target,
            via: "dev".into(),
            argv: argv.to_vec(),
            source_sha256: sha,
            source_files: n,
        });
    }
    if let Some(sdk) = &hosts.carried {
        let python = sdk_python(hosts)?;
        let (mut sha, mut n) = sdk_digest(&sdk.join("openswarm"))?;
        if let Some(f) = &extra {
            (sha, n) = combine(&sha, n, f)?;
            (sha, n) = optional_schema(&sha, n, &f.with_file_name("manifest.json"))?;
        }
        // isolated (-I), no bytecode (-B): the carried SDK goes first on the path, then the host
        // module runs as `openswarm-world` would
        let boot = "import runpy, sys; sys.path.insert(0, sys.argv.pop(1)); \
                    runpy.run_module('openswarm.host', run_name='__main__')";
        return Ok(WorldRecord {
            name: name.into(),
            target: target.clone(),
            via: "carried".into(),
            argv: vec![
                python.display().to_string(),
                "-IB".into(),
                "-c".into(),
                boot.into(),
                sdk.display().to_string(),
                target,
            ],
            source_sha256: sha,
            source_files: n,
        });
    }
    let Some(host) = (hosts.which)("openswarm-world") else {
        bail!("no world host: install the SDK (uv tool install openswarm, which provides openswarm-world)");
    };
    // the pin covers the installed package's Python sources (host, worlds, det, ...), never the
    // launcher alone
    let package = installed_package(&host, hosts)?;
    let (mut sha, mut n) = sdk_digest(&package)?;
    if n == 0 {
        bail!("the installed SDK at {} has no Python sources to pin", package.display());
    }
    if let Some(f) = &extra {
        (sha, n) = combine(&sha, n, f)?;
        (sha, n) = optional_schema(&sha, n, &f.with_file_name("manifest.json"))?;
    }
    Ok(WorldRecord {
        name: name.into(),
        target: target.clone(),
        via: "installed".into(),
        argv: vec![host.display().to_string(), target],
        source_sha256: sha,
        source_files: n,
    })
}

/// The SDK's floor.
const PYTHON_FLOOR: (u32, u32) = (3, 11);

/// The Python the carried SDK runs on: `OPENSWARM_PYTHON`, else the first of `python3.13`,
/// `python3.12`, `python3.11` and `python3` on `PATH` that is at least [`PYTHON_FLOOR`] (a stock
/// macOS `python3` is 3.9).
fn sdk_python(hosts: &Hosts) -> Result<PathBuf> {
    let new_enough = |p: &Path| {
        std::process::Command::new(p)
            .args(["-I", "-c", "import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    if let Some(p) = std::env::var_os("OPENSWARM_PYTHON").map(PathBuf::from) {
        if new_enough(&p) {
            return Ok(p);
        }
        bail!(
            "OPENSWARM_PYTHON={} is not Python {}.{} or newer",
            p.display(),
            PYTHON_FLOOR.0,
            PYTHON_FLOOR.1
        );
    }
    ["python3.13", "python3.12", "python3.11", "python3"]
        .into_iter()
        .filter_map(|n| (hosts.which)(n))
        .find(|p| new_enough(p))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "world programs need Python {}.{} or newer and none is on PATH: install one (or set OPENSWARM_PYTHON)",
                PYTHON_FLOOR.0,
                PYTHON_FLOOR.1
            )
        })
}

/// The directory of the `openswarm` package the launcher `host` runs: the launcher's shebang names
/// the interpreter of the environment the SDK is installed in (`#!/.../bin/python`, or
/// `#!/usr/bin/env python`), and that interpreter, isolated and writing no bytecode (`-IB`), says
/// where it imports `openswarm` from. The world pin is computed over that tree.
pub fn installed_package(host: &Path, hosts: &Hosts) -> Result<PathBuf> {
    use std::io::{BufRead as _, BufReader, Read as _};
    let f = std::fs::File::open(host)
        .map_err(|e| anyhow::anyhow!("world host {}: {e}", host.display()))?;
    let mut first = String::new();
    BufReader::new(f.take(4096)).read_line(&mut first)?;
    let Some(rest) = first.strip_prefix("#!") else {
        bail!(
            "world host {} has no shebang: the SDK's interpreter cannot be found",
            host.display()
        );
    };
    let mut words = rest.split_whitespace();
    let interp = match words.next() {
        Some(w) if w.ends_with("/env") => {
            let name =
                words.next().filter(|n| !n.is_empty() && !n.starts_with('-')).unwrap_or("python3");
            (hosts.which)(name).ok_or_else(|| {
                anyhow::anyhow!("world host {}: no {name} on PATH", host.display())
            })?
        }
        Some(w) => PathBuf::from(w),
        None => bail!("world host {} has an empty shebang", host.display()),
    };
    let out = std::process::Command::new(&interp)
        .args([
            "-IB",
            "-c",
            "import openswarm, os; print(os.path.dirname(os.path.abspath(openswarm.__file__)))",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| anyhow::anyhow!("the SDK's interpreter {}: {e}", interp.display()))?;
    if !out.status.success() {
        bail!(
            "the SDK's interpreter {} cannot import openswarm: {}",
            interp.display(),
            String::from_utf8_lossy(&out.stderr).lines().last().unwrap_or("")
        );
    }
    let dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    if !dir.join("host.py").is_file() || !dir.join("worlds").is_dir() {
        bail!("{} is not the openswarm SDK package (no host.py and worlds/)", dir.display());
    }
    Ok(dir)
}

/// Bind declarative validation data as well as executable source. Generic tree digests remain
/// unchanged; old SDK checkouts without this file still reproduce their historical identities.
fn sdk_digest(package: &Path) -> Result<(String, usize)> {
    let (sha, n) = crate::digest::tree(package, ".py")?;
    optional_schema(&sha, n, &package.join("param_schemas.json"))
}

fn optional_schema(sha: &str, n: usize, path: &Path) -> Result<(String, usize)> {
    match path.try_exists()? {
        true => combine(sha, n, path),
        false => Ok((sha.into(), n)),
    }
}

/// A digest over `sha` and one more file's.
fn combine(sha: &str, n: usize, file: &Path) -> Result<(String, usize)> {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(sha.as_bytes());
    h.update(b"\n");
    h.update(crate::digest::file(file)?.as_bytes());
    Ok((format!("sha256:{}", hex::encode(h.finalize())), n + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_world_container_runs_an_unpacked_bundle_by_its_entry_and_a_lone_file_by_its_path() {
        let d = std::env::temp_dir().join(format!("osw-world-container-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let target = format!("{}/world.py:Mine", d.display());
        let lone = container_file_argv(Path::new("/sdk"), &target, 0, "", "l=1").unwrap();
        assert_eq!(lone.last().unwrap(), "/world/world.py:Mine");
        std::fs::write(d.join("bundle.json"), r#"{"manifest":{"entry":"world:Mine"}}"#).unwrap();
        let bundled = container_file_argv(Path::new("/sdk"), &target, 0, "", "l=1").unwrap();
        assert!(bundled.ends_with(&[
            "--bundle".into(),
            "/world".into(),
            "--entry".into(),
            "world:Mine".into()
        ]));
        let _ = std::fs::remove_dir_all(&d);
    }

    fn nothing(_: &str) -> Option<PathBuf> {
        None
    }

    fn uv_only(n: &str) -> Option<PathBuf> {
        (n == "uv").then(|| PathBuf::from("/opt/uv"))
    }

    #[test]
    fn world_identity_binds_schema_bytes_and_preserves_old_source_digests() {
        struct OwnedDir(PathBuf);
        impl Drop for OwnedDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let stamp =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let owned = OwnedDir(
            std::env::temp_dir().join(format!("osr-world-schema-{}-{stamp}", std::process::id())),
        );
        let dir = &owned.0;
        std::fs::create_dir(dir).unwrap();
        std::fs::write(dir.join("host.py"), "# fixture\n").unwrap();
        let old = crate::digest::tree(dir, ".py").unwrap();
        assert_eq!(sdk_digest(dir).unwrap(), old);
        std::fs::write(dir.join("param_schemas.json"), "{\"default\":1}").unwrap();
        let first = sdk_digest(dir).unwrap();
        assert_eq!(first.1, old.1 + 1);
        assert_ne!(first.0, old.0);
        std::fs::write(dir.join("param_schemas.json"), "{\"default\":2}").unwrap();
        assert_ne!(sdk_digest(dir).unwrap().0, first.0);
        assert_eq!(crate::digest::tree(dir, ".py").unwrap(), old);
        let source = dir.join("world.py");
        std::fs::write(&source, "# custom fixture\n").unwrap();
        let custom = combine(&first.0, first.1, &source).unwrap();
        let sidecar = dir.join("manifest.json");
        assert_eq!(optional_schema(&custom.0, custom.1, &sidecar).unwrap(), custom);
        std::fs::write(&sidecar, "{\"api\":2}").unwrap();
        assert_ne!(optional_schema(&custom.0, custom.1, &sidecar).unwrap().0, custom.0);
    }

    #[test]
    fn built_ins_and_files() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        let hosts = Hosts { repo: Some(repo.clone()), carried: None, which: uv_only };
        let w = resolve("market", Path::new("/"), &hosts).unwrap();
        assert_eq!(w.via, "dev");
        assert_eq!(w.argv[0], "/opt/uv");
        assert_eq!(w.argv.last().unwrap(), "market");
        assert!(w.source_files >= 5 && w.source_sha256.starts_with("sha256:"), "{w:?}");

        let e = resolve("chess", Path::new("/"), &hosts).unwrap_err().to_string();
        assert_eq!(
            e,
            format!(
                "world \"chess\": a built-in ({}) or path/to/world.py:Class",
                BUILTIN.join(", ")
            )
        );
        let e = resolve("w.py:A;b", Path::new("/"), &hosts).unwrap_err().to_string();
        assert_eq!(e, "world \"w.py:A;b\": \"A;b\" is not a Python class name");
        let f = resolve("py/openswarm/src/openswarm/worlds/echo.py:Echo", &repo, &hosts).unwrap();
        assert!(f.target.starts_with('/') && f.target.ends_with("echo.py:Echo"), "{f:?}");
        assert_eq!(f.source_files, w.source_files + 1);

        let e =
            resolve("market", Path::new("/"), &Hosts { repo: None, carried: None, which: nothing })
                .unwrap_err()
                .to_string();
        assert!(e.starts_with("no world host"), "{e}");
        let e = resolve(
            "market",
            Path::new("/"),
            &Hosts { repo: Some(repo), carried: None, which: nothing },
        )
        .unwrap_err();
        assert!(e.to_string().contains("install uv"), "{e}");
    }
}
