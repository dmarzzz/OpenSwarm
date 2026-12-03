//! `provenance.json` (`openswarm.provenance/1`, #8 A5, ADR-0006 U9): what a run ran on, gathered
//! when the bundle is written from what the run directory already holds, and nothing guessed.
//!
//! **Sources.** A development run: `manifest.json` (this binary's version, commit and sha256, the
//! image's digest kind, the machine, the lock's sha256), `world.json` (the world's entry and
//! source digest), `config.json` (the resolved params) and `spend.jsonl` (the models the gateway
//! served). A native run reads `public/` only: `public/seal.json`'s `provenance` (written by the
//! controller at the seal from the admitted descriptor and the root-owned registration documents)
//! and `public/calls.jsonl`. Both take the image and every agent's client and requested model
//! from the plan the bundle carries (`plan.json`, the snapshot's). Both read the trial manifest
//! (`benchmark.json`, PERF_DATA.md §10) when there is one.
//!
//! **Absent, never null.** A field the run's kind does not have, or whose source is missing, is
//! left out; every digest is `sha256:<64 lowercase hex>` or absent. `components` repeats every
//! digest as one flat row (`kind`, `name`, `digest`, `version`, `role`, `field`) so an archive can
//! index runs by component without knowing this layout.
//!
//! **Bounded.** Documents are read through [`source::read_json`] (at most [`source::MAX_LINE`]
//! bytes each); the calls file is streamed with a byte cap ([`CALLS_MAX_BYTES`]) and a line cap,
//! and per-agent model sets are capped ([`MODELS_PER_AGENT`]). A cap hit says so
//! (`agentsServedComplete: false`) instead of failing.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead as _, BufReader, Read as _},
    path::Path,
};

use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};

use crate::source::{self, Layout};

/// The member's name in the bundle.
pub const FILE: &str = "provenance.json";
/// The document's schema.
pub const SCHEMA: &str = "openswarm.provenance/1";
/// The most bytes of the calls file read for the served models.
pub const CALLS_MAX_BYTES: u64 = 256 << 20;
/// The most distinct served models kept per agent.
pub const MODELS_PER_AGENT: usize = 16;
/// The most agents the served models are kept for.
pub const MAX_AGENTS: usize = 10_000;
/// The trial manifest's size limit (PERF_DATA.md §10).
pub const BENCHMARK_MAX: u64 = 256 << 10;

/// `sha256:<hex>` from `sha256:<hex>` or a bare 64 hex string (case folded); `None` otherwise.
pub fn sha256_of(v: &Value) -> Option<String> {
    let s = v.as_str()?;
    let hex = s.strip_prefix("sha256:").unwrap_or(s).to_ascii_lowercase();
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| format!("sha256:{hex}"))
}

/// A non-empty string, at most 256 bytes.
fn text(v: &Value) -> Option<Value> {
    v.as_str().filter(|s| !s.is_empty() && s.len() <= 256).map(Value::from)
}

/// The plan's image reference, unless the plan scrubbed it (`<path>`, a `process` run's binary
/// path): a placeholder names nothing.
fn reference(v: &Value) -> Option<Value> {
    text(v).filter(|r| !r.as_str().is_some_and(|r| r.starts_with('<')))
}

/// Insert `v` under `k` when it is present.
fn put(m: &mut Map<String, Value>, k: &str, v: Option<Value>) {
    if let Some(v) = v {
        m.insert(k.into(), v);
    }
}

/// Insert the object `v` under `k` when it holds anything.
fn put_obj(m: &mut Map<String, Value>, k: &str, v: Map<String, Value>) {
    if !v.is_empty() {
        m.insert(k.into(), Value::Object(v));
    }
}

/// `v` with every null and every empty object removed, recursively.
fn prune(v: Value) -> Option<Value> {
    match v {
        Value::Null => None,
        Value::Object(m) => {
            let m: Map<String, Value> =
                m.into_iter().filter_map(|(k, v)| Some((k, prune(v)?))).collect();
            (!m.is_empty()).then_some(Value::Object(m))
        }
        Value::Array(a) => Some(Value::Array(a.into_iter().filter_map(prune).collect())),
        other => Some(other),
    }
}

/// A world's entry from `world.json`'s `target`: a built-in name as is,
/// `<path>/<module>.py:<Class>` as `<module>:<Class>`.
fn entry_of(target: &str) -> Option<Value> {
    if !target.contains('/') {
        return Some(target.into());
    }
    let (path, class) = target.rsplit_once(':')?;
    let module = Path::new(path).file_stem()?.to_str()?;
    (!module.is_empty() && !class.is_empty()).then(|| format!("{module}:{class}").into())
}

/// The agent's short name (`agent-2`) from the gateway's `local/agent-2`.
fn short(agent: &str) -> &str {
    agent.rsplit('/').next().unwrap_or(agent)
}

/// The distinct models of the calls the gateway settled with a 2xx status, per agent: a
/// development `spend.jsonl` line, or a native `public/calls.jsonl` line with `phase: settled`
/// (a `dispatched` line has no status). The agent is the gateway's, stamped from the edge's
/// identity, never a guest's claim. `None` when the file is absent; the flag says every line
/// was read and no cap was hit.
fn served(path: &Path) -> Option<(BTreeMap<String, BTreeSet<String>>, bool)> {
    let f = source::open_record(path).ok()?;
    let mut r = BufReader::new(f.take(CALLS_MAX_BYTES));
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut complete = true;
    let mut read = 0u64;
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = match (&mut r).take(source::MAX_LINE as u64 + 1).read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => {
                complete = false;
                break;
            }
        };
        read += n as u64;
        if line.last() != Some(&b'\n') {
            // a line over the cap, or the byte cap cut the file: stop, and say so
            complete = false;
            break;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line) else { continue };
        let ok = v["status"].as_u64().is_some_and(|s| (200..300).contains(&s)) &&
            v.get("phase").is_none_or(|p| p == "settled");
        let (Some(agent), Some(model)) = (v["agent"].as_str(), v["model"].as_str()) else {
            continue;
        };
        if !ok || agent.is_empty() || model.is_empty() || model.len() > 128 {
            continue;
        }
        let key = short(agent);
        if !out.contains_key(key) && out.len() >= MAX_AGENTS {
            complete = false;
            continue;
        }
        let set = out.entry(key.to_string()).or_default();
        if set.len() < MODELS_PER_AGENT || set.contains(model) {
            set.insert(model.to_string());
        } else {
            complete = false;
        }
    }
    if read >= CALLS_MAX_BYTES {
        complete = false;
    }
    Some((out, complete))
}

/// The trial manifest's digest and names, when the run has one (PERF_DATA.md §10).
fn benchmark(path: &Path) -> Option<Value> {
    let f = source::open_record(path).ok()?;
    let mut raw = Vec::new();
    f.take(BENCHMARK_MAX + 1).read_to_end(&mut raw).ok()?;
    if raw.len() as u64 > BENCHMARK_MAX {
        return None;
    }
    let mut b = Map::new();
    b.insert("sha256".into(), format!("sha256:{}", hex::encode(Sha256::digest(&raw))).into());
    if let Ok(v) = serde_json::from_slice::<Value>(&raw) {
        for k in ["campaign", "trial", "role"] {
            put(&mut b, k, text(&v[k]));
        }
    }
    Some(Value::Object(b))
}

/// The run's `provenance.json`, for `run` laid out as `layout`. `plan` is the plan the bundle
/// carries as `plan.json` (the snapshot's), `manifest` the development manifest (unused on
/// native); `rid` and `source_name` name the run as the bundle does.
pub fn build(
    run: &Path,
    layout: Layout,
    plan: &Value,
    manifest: &Value,
    rid: &str,
    source_name: &Value,
) -> Value {
    let mut p = Map::new();
    p.insert("schema".into(), SCHEMA.into());
    p.insert("rid".into(), rid.into());
    put(&mut p, "sourceName", text(source_name));
    p.insert("layout".into(), layout.as_str().into());
    let (calls, bench) = match layout {
        Layout::Dev => (run.join("spend.jsonl"), run.join("benchmark.json")),
        Layout::Native => {
            let public = run.join(source::PUBLIC);
            (public.join("calls.jsonl"), public.join("benchmark.json"))
        }
    };
    match layout {
        Layout::Dev => dev(run, manifest, plan, &mut p),
        Layout::Native => {
            let seal = source::read_json(&run.join(source::PUBLIC).join(source::SEAL))
                .unwrap_or(Value::Null);
            native(&seal["provenance"], plan, &mut p);
        }
    }
    agents(plan, &calls, &mut p);
    put(&mut p, "benchmark", benchmark(&bench));
    let components = components(&p);
    p.insert("components".into(), components.into());
    prune(Value::Object(p)).unwrap_or_else(|| json!({}))
}

/// The development run's fields, from its manifest, `world.json`, `config.json` and plan.
fn dev(run: &Path, manifest: &Value, plan: &Value, p: &mut Map<String, Value>) {
    let mut openswarm = Map::new();
    put(&mut openswarm, "version", text(&manifest["openswarm"]["version"]));
    put(&mut openswarm, "commit", text(&manifest["openswarm"]["commit"]));
    put(
        &mut openswarm,
        "sha256",
        sha256_of(&manifest["binaries"]["openswarm"]["sha256"]).map(Into::into),
    );
    put_obj(p, "openswarm", openswarm);
    if let Some(l) = sha256_of(&manifest["lock"]["sha256"]) {
        p.insert("lock".into(), json!({ "sha256": l }));
    }

    let world_json = source::read_json(&run.join("world.json")).unwrap_or(Value::Null);
    let config = source::read_json(&run.join(source::CONFIG)).unwrap_or(Value::Null);
    let mut world = Map::new();
    put(&mut world, "name", text(&world_json["name"]).or_else(|| text(&plan["world"]["name"])));
    // a host program world: what the SDK host loads, a built-in's name or a file's
    // `<module>:<Class>` (never the host path); a guest world names no entry
    put(&mut world, "entry", text(&world_json["target"]).and_then(|t| entry_of(t.as_str()?)));
    put(&mut world, "bundleSha256", sha256_of(&world_json["bundle_sha256"]).map(Into::into));
    put(&mut world, "sourceSha256", sha256_of(&world_json["source_sha256"]).map(Into::into));
    put(&mut world, "specSha256", sha256_of(&manifest["files"][source::SPEC]).map(Into::into));
    put(&mut world, "seed", plan["world"].get("seed").cloned());
    put(&mut world, "params", config.get("params").filter(|v| v.is_object()).cloned());
    put_obj(p, "world", world);
    // a guest world's root-owned SDK and interpreter pins
    if let Some(h) = sha256_of(&world_json["sdk_sha256"]) {
        p.insert("sdk".into(), json!({ "sha256": h }));
    }
    if let Some(h) = sha256_of(&world_json["python"]) {
        p.insert("python".into(), json!({ "sha256": h }));
    }

    let mut image = Map::new();
    put(&mut image, "reference", reference(&plan["image"]["reference"]));
    put(&mut image, "digest", sha256_of(&plan["image"]["digest"]).map(Into::into));
    if image.contains_key("digest") {
        let of = match manifest["sandbox"]["image"]["digest_of"].as_str() {
            Some("manifest") => Some("oci-manifest".into()),
            Some(o) => text(&Value::from(o)),
            None => None,
        };
        put(&mut image, "digestOf", of);
        // the launch-manifest digest the seal linked to this image from its build's inputs.json,
        // only when that build made the pinned image; the native run records the same identity
        put(
            &mut image,
            "launchesDigest",
            sha256_of(&manifest["sandbox"]["image"]["launchesDigest"]).map(Into::into),
        );
    }
    put_obj(p, "image", image);
    if let Some(h) = manifest.get("host").filter(|h| h.is_object()) {
        p.insert("host".into(), h.clone());
    }
}

/// The native run's fields, from `public/seal.json`'s `provenance` and `public/plan.json`.
fn native(sp: &Value, plan: &Value, p: &mut Map<String, Value>) {
    let mut openswarm = Map::new();
    put(&mut openswarm, "version", text(&sp["openswarm"]["version"]));
    put(&mut openswarm, "commit", text(&sp["openswarm"]["commit"]));
    put(&mut openswarm, "sha256", sha256_of(&sp["openswarm"]["sha256"]).map(Into::into));
    put_obj(p, "openswarm", openswarm);
    let mut kit = Map::new();
    let k = &sp["controller"]["kit"];
    put(&mut kit, "digest", sha256_of(&k["digest"]).map(Into::into));
    put(&mut kit, "source", sha256_of(&k["source"]).map(Into::into));
    put(
        &mut kit,
        "commit",
        k["commit"]
            .as_str()
            .filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()))
            .map(Into::into),
    );
    put_obj(p, "kit", kit);
    if let Some(l) = sha256_of(&sp["controller"]["lockSha256"]) {
        p.insert("lock".into(), json!({ "sha256": l }));
    }

    let w = &sp["world"];
    let mut world = Map::new();
    put(&mut world, "name", text(&w["name"]).or_else(|| text(&plan["world"]["name"])));
    put(&mut world, "entry", text(&w["entry"]));
    put(&mut world, "api", w.get("api").filter(|v| v.is_u64()).cloned());
    put(&mut world, "bundleSha256", sha256_of(&w["bundleSha256"]).map(Into::into));
    put(&mut world, "specSha256", sha256_of(&w["specSha256"]).map(Into::into));
    put(&mut world, "seed", w.get("seed").or_else(|| plan["world"].get("seed")).cloned());
    put(&mut world, "params", w.get("params").filter(|v| v.is_object()).cloned());
    put_obj(p, "world", world);
    for k in ["sdk", "python"] {
        if let Some(h) = sha256_of(&sp[k]["sha256"]) {
            p.insert(k.into(), json!({ "sha256": h }));
        }
    }

    let artifacts: Map<String, Value> = sp["artifacts"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(n, _)| n.len() <= 64)
        .filter_map(|(n, h)| Some((n.clone(), sha256_of(h)?.into())))
        .collect();
    let mut image = Map::new();
    put(&mut image, "reference", reference(&plan["image"]["reference"]));
    let digest =
        sha256_of(&plan["image"]["digest"]).or_else(|| sha256_of(&artifacts["guest-image"]));
    // the native image is the registered rootfs file; its sha256 is the file's
    image.insert("digestOf".into(), if digest.is_some() { "rootfs".into() } else { Value::Null });
    put(&mut image, "digest", digest.map(Into::into));
    put(&mut image, "launchesDigest", sha256_of(&sp["image"]["launchesDigest"]).map(Into::into));
    put_obj(p, "image", image);

    let mut vmm = Map::new();
    for k in ["firecracker", "jailer", "kernel"] {
        let mut a = Map::new();
        put(&mut a, "sha256", artifacts.get(k).cloned());
        if k == "firecracker" {
            put(&mut a, "version", text(&sp["firecracker"]["version"]));
        }
        put_obj(&mut vmm, k, a);
    }
    put_obj(p, "vmm", vmm);
    put_obj(p, "artifacts", artifacts);
    if let Some(h) = sp.get("host").filter(|h| h.is_object()) {
        p.insert("host".into(), h.clone());
    }
}

/// Every agent of the plan: its client (name, and on native its registered sha256), the model the
/// plan asked for and the models the gateway served it.
fn agents(plan: &Value, calls: &Path, p: &mut Map<String, Value>) {
    let served = served(calls);
    let artifacts = p.get("artifacts").cloned().unwrap_or(Value::Null);
    let mut out = Vec::new();
    for a in plan["agents"].as_array().into_iter().flatten() {
        let Some(name) = a["agent"].as_str().filter(|n| !n.is_empty() && n.len() <= 64) else {
            continue;
        };
        let mut agent = Map::new();
        agent.insert("agent".into(), name.into());
        let mut client = Map::new();
        if let Some(c) = text(&a["client"]) {
            put(
                &mut client,
                "sha256",
                c.as_str().and_then(|c| sha256_of(&artifacts[c])).map(Into::into),
            );
            client.insert("name".into(), c);
        }
        put_obj(&mut agent, "client", client);
        let mut model = Map::new();
        put(&mut model, "requested", text(&a["model"]));
        if let Some((by_agent, _)) = &served {
            let models: Vec<Value> =
                by_agent.get(name).into_iter().flatten().map(|m| m.as_str().into()).collect();
            model.insert("served".into(), models.into());
        }
        put_obj(&mut agent, "model", model);
        out.push(Value::Object(agent));
    }
    if !out.is_empty() {
        p.insert("agents".into(), out.into());
    }
    if let Some((_, complete)) = served {
        p.insert("agentsServedComplete".into(), complete.into());
    }
}

/// Every digest above as a flat row: `{kind, name, digest, version, role, field}`, `field` the
/// dotted path it came from.
fn components(p: &Map<String, Value>) -> Vec<Value> {
    let mut rows = Vec::new();
    let mut row = |kind: &str,
                   name: Option<&Value>,
                   digest: Option<&Value>,
                   version: Option<&Value>,
                   role: Option<&str>,
                   field: String| {
        let Some(d) = digest.and_then(Value::as_str) else { return };
        let mut r = json!({"kind": kind, "digest": d, "field": field});
        if let Some(n) = name.and_then(Value::as_str) {
            r["name"] = n.into();
        }
        if let Some(v) = version.and_then(Value::as_str) {
            r["version"] = v.into();
        }
        if let Some(role) = role {
            r["role"] = role.into();
        }
        rows.push(r);
    };
    let o = |k: &str| p.get(k).cloned().unwrap_or(Value::Null);
    let (os, kit, lock, world, image, vmm) =
        (o("openswarm"), o("kit"), o("lock"), o("world"), o("image"), o("vmm"));
    row("openswarm", None, os.get("sha256"), os.get("version"), None, "openswarm.sha256".into());
    row("kit", None, kit.get("digest"), kit.get("commit"), None, "kit.digest".into());
    row("lock", None, lock.get("sha256"), None, None, "lock.sha256".into());
    row(
        "world",
        world.get("name"),
        world.get("bundleSha256"),
        None,
        None,
        "world.bundleSha256".into(),
    );
    row(
        "world-source",
        world.get("name"),
        world.get("sourceSha256"),
        None,
        None,
        "world.sourceSha256".into(),
    );
    row("spec", None, world.get("specSha256"), None, None, "world.specSha256".into());
    for k in ["sdk", "python"] {
        row(k, None, o(k).get("sha256"), None, None, format!("{k}.sha256"));
    }
    row("image", image.get("reference"), image.get("digest"), None, None, "image.digest".into());
    row(
        "image-launches",
        image.get("reference"),
        image.get("launchesDigest"),
        None,
        None,
        "image.launchesDigest".into(),
    );
    for k in ["firecracker", "jailer", "kernel"] {
        row(k, None, vmm[k].get("sha256"), vmm[k].get("version"), None, format!("vmm.{k}.sha256"));
    }
    // the remaining registered artifacts (the world image, the pinned clients, the helpers)
    for (n, d) in o("artifacts").as_object().into_iter().flatten() {
        if !["openswarm", "firecracker", "jailer", "kernel", "guest-image"].contains(&n.as_str()) {
            row(
                "artifact",
                Some(&Value::from(n.as_str())),
                Some(d),
                None,
                None,
                format!("artifacts.{n}"),
            );
        }
    }
    for (i, a) in o("agents").as_array().into_iter().flatten().enumerate() {
        let c = &a["client"];
        row(
            "client",
            c.get("name"),
            c.get("sha256"),
            None,
            a["agent"].as_str(),
            format!("agents.{i}.client.sha256"),
        );
    }
    row(
        "benchmark",
        o("benchmark").get("trial"),
        o("benchmark").get("sha256"),
        None,
        None,
        "benchmark.sha256".into(),
    );
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests_are_normalised_or_absent() {
        let h = "A".repeat(64);
        assert_eq!(sha256_of(&json!(h)), Some(format!("sha256:{}", "a".repeat(64))));
        assert_eq!(
            sha256_of(&json!(format!("sha256:{}", "b".repeat(64)))),
            Some(format!("sha256:{}", "b".repeat(64)))
        );
        assert_eq!(sha256_of(&json!("sha256:zz")), None);
        assert_eq!(sha256_of(&json!(null)), None);
    }

    #[test]
    fn a_file_world_entry_names_no_host_path() {
        assert_eq!(entry_of("market"), Some(json!("market")));
        assert_eq!(entry_of("/home/u/worlds/mine.py:Mine"), Some(json!("mine:Mine")));
        assert_eq!(entry_of("/home/u/worlds/mine.py"), None);
    }

    #[test]
    fn prune_drops_nulls_and_empty_objects() {
        assert_eq!(
            prune(json!({"a": null, "b": {}, "c": {"d": null}, "e": [1, null], "f": 0})),
            Some(json!({"e": [1], "f": 0}))
        );
    }
}
