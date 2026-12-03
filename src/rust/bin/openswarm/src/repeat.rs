//! `openswarm repeat RUN`: a new run of the same world, kit and spec (WORLD_UX slice 6).
//!
//! **Repeat is not replay.** `replay RUN` feeds the recorded inputs through a fresh world and must
//! reproduce every event bit for bit; it proves the record. `repeat RUN` starts a new experiment
//! with the same declaration: real models answer differently each time, so its events, scores and
//! usage are a new sample of the same experiment (a play record repeats exactly, since scripted
//! agents on a simulated clock are deterministic).
//!
//! **By digest, never by path.** The record names its spec by the sha256 in its manifest
//! (`files["spec.toml"]`) and its world by the bundle digest the manifest records (or
//! `world.json`'s, checked against the manifest); both come from the local content store (`cas`),
//! whose entries are checked against their digests. Nothing the record says about where things were
//! (the spec's `world.name` path, `world.json`'s `target` and `argv`, the record's own `spec.toml`)
//! is read or run: a tampered recorded path changes nothing, and a digest that is not in the store
//! refuses. The provider key is the current configuration's (`--key-file`, else
//! `OPENSWARM_KEY_FILE`, else the gateway's default), never the recorded spec's `gateway.key_file`.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use serde_json::{json, Value};

/// What `repeat` takes.
#[derive(Debug, Clone, Default)]
pub struct Opts {
    pub run: PathBuf,
    pub plan: bool,
    pub runs: PathBuf,
    pub key_file: Option<PathBuf>,
    pub host_dev: bool,
}

/// What `prepare` resolved.
#[derive(Debug, Clone)]
pub struct Prepared {
    /// The repeat's spec, written into its directory.
    pub spec: PathBuf,
    pub spec_sha256: String,
    pub bundle_sha256: Option<String>,
    /// The play record's settings when the record is a play record (`agents`, `seconds`,
    /// `policy`, `stepMs`).
    pub play: Option<Value>,
    pub world: String,
}

/// A record file's bytes, only if they hash to the manifest's digest for it.
fn verified(run: &Path, files: &serde_json::Map<String, Value>, name: &str) -> Result<Vec<u8>> {
    let want = files
        .get(name)
        .and_then(Value::as_str)
        .with_context(|| format!("the record's manifest lists no digest for {name}"))?;
    let bytes = std::fs::read(run.join(name)).with_context(|| name.to_string())?;
    if crate::cas::hex_of(want)? != crate::cas::digest(&bytes) {
        bail!("{name} does not match the record's manifest (changed after the run): refused");
    }
    Ok(bytes)
}

/// The entry file of the catalog world whose checkout bytes pack to digest `d`, if any.
fn catalog_entry(d: &str) -> Option<String> {
    let c = crate::knobs::catalog().ok().flatten()?;
    c.worlds.values().find_map(|w| {
        let (raw, _) = crate::project::pack_dir(&c.root.join(&w.dir)).ok()?;
        (crate::cas::digest(&raw) == d).then(|| {
            let (file, class) = c.entry_file(w);
            format!("{}:{class}", file.display())
        })
    })
}

/// Resolve the record's spec and world by digest from the store at `cas_root` and write the
/// repeat's spec (and its lock) into `out`, which must not exist.
pub fn prepare(
    run: &Path,
    out: &Path,
    key_file: Option<&Path>,
    cas_root: &Path,
) -> Result<Prepared> {
    let manifest: Value =
        openswarm_record::read_json(&run.join("manifest.json")).with_context(|| {
            format!(
                "{}: no manifest.json: repeat resolves a sealed record's digests",
                run.display()
            )
        })?;
    let files = manifest["files"].as_object().context("the record's manifest lists no files")?;
    let spec_digest = files.get("spec.toml").and_then(Value::as_str).context(
        "the record's manifest names no spec.toml digest (a bare-world play has no spec to repeat)",
    )?;
    let spec_hex = crate::cas::hex_of(spec_digest)?.to_string();
    let text = crate::cas::get_in(cas_root, &spec_hex).map_err(|e| {
        anyhow::anyhow!(
            "{e:#}\nthe spec this record ran (sha256 {spec_hex}) is not in this machine's content store: repeat runs \
             only what it can resolve by digest (run, play --record and sweep keep their spec there)"
        )
    })?;
    let text = String::from_utf8(text).context("the stored spec is not UTF-8")?;
    let (text, _) = crate::sweep::strip(&text);
    let mut doc: toml::Table = text.parse().context("the stored spec")?;
    let world = doc
        .get("world")
        .and_then(|w| w.get("name"))
        .and_then(toml::Value::as_str)
        .context("the stored spec names no world")?
        .to_string();
    let mut bundle = None;
    let world_name = if openswarm_record::world::BUILTIN.contains(&world.as_str()) {
        world.clone()
    } else {
        // the world by its bundle digest: the manifest's, else world.json checked against it
        let w: Value = match manifest["world"]["bundle_sha256"].as_str() {
            Some(_) => manifest["world"].clone(),
            None => serde_json::from_slice(&verified(run, files, "world.json")?)?,
        };
        let d = w["bundle_sha256"].as_str().with_context(|| {
            "the record names no bundle digest for its world, so repeat cannot resolve it by digest \
             (a world guest's record and play --record name one)"
        })?;
        let d = crate::cas::hex_of(d)?.to_string();
        bundle = Some(d.clone());
        // a catalog world whose bytes in this checkout still hash to the digest: its pinned
        // entry file (a trusted catalog world, as `play` treats it); the bytes are the same
        if let Some(entry) = catalog_entry(&d) {
            entry
        } else {
            let (dir, entry) = crate::cas::unpack_bundle_in(cas_root, &d).map_err(|e| {
            anyhow::anyhow!("{e:#}\nthe world bundle {d} is not in the content store: openswarm build (or check) in its project keeps it there")
        })?;
            let (module, class) = entry.split_once(':').context("bundle entry")?;
            format!("{}:{class}", dir.join(format!("{module}.py")).display())
        }
    };
    if let Some(toml::Value::Table(w)) = doc.get_mut("world") {
        w.insert("name".into(), toml::Value::String(world_name.clone()));
    }
    if let Some(toml::Value::Table(g)) = doc.get_mut("gateway") {
        g.remove("key_file");
        let current = key_file
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("OPENSWARM_KEY_FILE").map(PathBuf::from));
        if let Some(k) = current {
            g.insert("key_file".into(), toml::Value::String(k.display().to_string()));
        }
    }
    let play = match verified(run, files, "play.json") {
        Ok(b) => Some(serde_json::from_slice::<Value>(&b)?),
        Err(_) if !run.join("play.json").exists() => None,
        Err(e) => return Err(e),
    };
    std::fs::create_dir_all(out.parent().unwrap_or(Path::new(".")))?;
    std::fs::create_dir(out)
        .with_context(|| format!("{} must be a new directory", out.display()))?;
    let run_name = run.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let header = format!(
        "# repeat of {run_name} (openswarm repeat): spec sha256 {spec_hex}{} from the content store.\n\
         # A new sample of the same experiment, not a replay (openswarm replay re-derives the record bit for bit).\n",
        bundle.as_deref().map(|b| format!(", world bundle {b}")).unwrap_or_default()
    );
    let spec = out.join(crate::check::PROJECT);
    std::fs::write(&spec, header + &toml::to_string(&doc)?)?;
    let claimed = verified(run, files, "lineage.json")
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .map(|l| l["lineage"].clone());
    let lock = json!({"schema": "openswarm.lock/1",
        "note": "written by openswarm repeat; the spec and world were resolved by digest",
        "world": {"name": world, "bundle_sha256": bundle},
        "lineage": {"from": "repeat", "of": run_name, "spec_sha256": spec_hex,
                    "bundle_sha256": bundle, "project": claimed}});
    std::fs::write(out.join(crate::project::LOCK), serde_json::to_string_pretty(&lock)? + "\n")?;
    Ok(Prepared { spec, spec_sha256: spec_hex, bundle_sha256: bundle, play, world: world_name })
}

/// `openswarm repeat RUN`.
pub fn run(o: &Opts) -> Result<i32> {
    let t0 = std::time::Instant::now();
    let root = crate::cas::root().context("no content store: set HOME or OPENSWARM_CAS")?;
    let name = o.run.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let name = if name == "play" {
        o.run
            .parent()
            .and_then(Path::file_name)
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or(name)
    } else {
        name
    };
    let out = crate::cas::fresh_dir(&o.runs.join("repeats"), &name);
    let p = prepare(&o.run, &out, o.key_file.as_deref(), &root)?;
    println!(
        "repeat: {} -> {} (spec {}..., world {}{}), resolved by digest in {} ms",
        o.run.display(),
        p.spec.display(),
        &p.spec_sha256[..12],
        p.world,
        p.bundle_sha256.as_deref().map(|b| format!(", bundle {}...", &b[..12])).unwrap_or_default(),
        t0.elapsed().as_millis()
    );
    println!(
        "repeat is a new run of the same experiment: real models answer differently each time, so expect a new sample, \
         not the same events (openswarm replay {} reproduces the record bit for bit)",
        o.run.display()
    );
    if o.plan {
        return Ok(0);
    }
    if let Some(play) = &p.play {
        let record = out.join("play");
        let opts = crate::play::Opts {
            target: Some(p.spec.display().to_string()),
            agents: play["agents"].as_u64().map(|n| n as u32),
            seconds: play["seconds"].as_f64(),
            policy: play["policy"].as_str().map(str::to_string),
            seed: None,
            step_ms: play["stepMs"].as_i64().unwrap_or(100),
            host_dev: o.host_dev,
            record: Some(record),
        };
        return crate::play::run(&opts);
    }
    let opts = crate::run::Opts {
        rid: None,
        spec: p.spec,
        runs: o.runs.clone(),
        image: None,
        ready_timeout: std::time::Duration::from_secs(180),
        endgame_timeout: std::time::Duration::from_secs(60),
        deployment: None,
        evidence: PathBuf::from(".runs/rust-migration/native"),
        no_archive: false,
    };
    tokio::runtime::Runtime::new()?.block_on(crate::run::run(opts))
}
