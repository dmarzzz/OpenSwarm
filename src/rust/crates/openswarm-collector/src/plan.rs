//! `run.plan` (SPEC §5.3): `plan.json` when the orchestrator wrote one (P1), else the same shape
//! synthesized from `config.json`, `gateway.json` and `spec.toml` (and, once sealed, the manifest's
//! image), as the reference tap derives it.
//!
//! Either way the plan is scrubbed: no key, path, socket, endpoint, port or argv survives. The
//! synthesized plan reads `gateway.json` for its mode, models and caps only; its `key_file` is
//! never copied, nor is `spec.toml`'s `[gateway] key_file`.

use std::path::Path;

use serde_json::{json, Map, Value};

use crate::{
    event::agent_name,
    source::{self, Layout},
};

/// A plan and where it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    /// The plan object (SPEC §5.3 `run.plan` fields).
    pub v: Value,
    /// Its time: the plan's own `atMs` if any, else the world clock's epoch in `config.json`.
    pub t: Option<i64>,
}

impl Plan {
    /// Whether the run is watched live (`[observe] live`, default true).
    pub fn live(&self) -> bool {
        self.v["live"].as_bool().unwrap_or(true)
    }

    /// The agents in slot order: `(agent, slot)`.
    pub fn slots(&self) -> Vec<(String, u64)> {
        self.v["agents"]
            .as_array()
            .map(|a| {
                a.iter()
                    .enumerate()
                    .filter_map(|(i, x)| {
                        let name = agent_name(x["agent"].as_str()?)?;
                        Some((name, x["slot"].as_u64().unwrap_or(i as u64 + 1)))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The host's name, when the plan carries one.
    pub fn host(&self) -> Option<String> {
        self.v["host"]["name"].as_str().map(|s| crate::event::cap(s, 64))
    }

    /// The rid the plan names (`rid`, P1 with A1), when it is one safe id.
    pub fn rid(&self) -> Option<String> {
        self.v["rid"].as_str().filter(|s| safe_rid(s)).map(String::from)
    }
}

/// Whether `s` can be a rid: 1 to 128 of `[A-Za-z0-9._-]`, not starting with `.`, the same shape
/// the provider accepts in a URL.
pub fn safe_rid(s: &str) -> bool {
    !s.is_empty() &&
        s.len() <= 128 &&
        !s.starts_with('.') &&
        s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// The run's rid (LIVE_API §3, ADR-0006), decided once when the plan is first read and kept for
/// the life of the built log: the plan's own `rid` when the orchestrator minted one; else, for a
/// run recorded before rids existed whose manifest already exists, `imp-` plus the hex of its
/// record digest ([`crate::normalize::files_digest`]); else `None`, and the collector keeps the
/// run directory's name, as every build did before rids (a live run from an older binary). On the
/// native layout the manifest is the seal's file table (`public/seal.json`, [`source::read_seal`]),
/// trusted only from a strict parse, so a native run and a development run get their `imp-` rid
/// by one rule; the collector opens nothing outside `public/`.
pub fn rid_of(run: &Path, plan: &Plan, layout: Layout) -> Option<String> {
    if let Some(r) = plan.rid() {
        return Some(r);
    }
    let manifest = match layout {
        Layout::Dev => source::read_json(&run.join(source::MANIFEST))?,
        Layout::Native => {
            let seal = source::read_seal(run, layout)?;
            if seal["strict"] != true {
                return None;
            }
            seal["manifest"].clone()
        }
    };
    let digest = crate::normalize::files_digest(&manifest)?;
    let hex = digest.strip_prefix("sha256:")?;
    Some(format!("imp-{hex}"))
}

/// The run's plan, or `None` while neither `plan.json` nor `config.json` can be read. On the
/// native layout only `public/plan.json` is read (the controller writes it before the first
/// START, N2): nothing is synthesized from private records, and a plan without `sourceName` gets
/// the run directory's name there.
pub fn read(run: &Path, layout: Layout) -> Option<Plan> {
    let config = match layout {
        Layout::Dev => source::read_json(&run.join(source::CONFIG)),
        Layout::Native => None,
    };
    let epoch = config.as_ref().and_then(|c| c["clock"]["epochMs"].as_i64());
    if let Some(mut p) = source::read_json(&source::plan_path(run, layout)) {
        if !p.is_object() {
            return None;
        }
        // a native plan written before the controller named its directory (`sourceName`) gets
        // the run directory's name, so the row keeps it whatever rid the seal gives the run
        if layout == Layout::Native &&
            p.get("sourceName").is_none() &&
            let Some(name) = run.file_name().and_then(|n| n.to_str())
        {
            p["sourceName"] = name.into();
        }
        scrub(&mut p);
        normalize_agents(&mut p);
        let t = p["atMs"].as_i64().or(epoch);
        return Some(Plan { v: p, t });
    }
    if layout == Layout::Native {
        return None;
    }
    let config = config?;
    let gateway = source::read_json(&run.join(source::GATEWAY));
    let spec = source::read_doc(&run.join(source::SPEC))
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| toml::from_str::<toml::Value>(&s).ok())
        .and_then(|t| serde_json::to_value(t).ok())
        .unwrap_or(Value::Null);
    // a sealed run's manifest names the image and runtime, as the reference tap's plan does
    let manifest = source::read_json(&run.join(source::MANIFEST));
    let mut p = synthesize(&config, gateway.as_ref(), &spec, manifest.as_ref());
    // a record with no plan of its own has no minted rid: its name is its directory's, and the
    // row's `name` is taken from here (`reduce`), whatever rid `rid_of` gives it
    if let Some(name) = run.file_name().and_then(|n| n.to_str()) {
        p["sourceName"] = name.into();
    }
    scrub(&mut p);
    Some(Plan { v: p, t: epoch })
}

/// The plan's shape from today's files (P1 not landed), as the reference tap derives it: top-level
/// fields that would be null are left out, and the image and runtime come from the manifest when
/// the run has sealed (a live build's plan has neither).
pub fn synthesize(
    config: &Value,
    gateway: Option<&Value>,
    spec: &Value,
    manifest: Option<&Value>,
) -> Value {
    let a = &spec["agents"];
    let agents: Vec<Value> = config["agents"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .enumerate()
        .map(|(i, raw)| {
            let slot = i as u64 + 1;
            let name = agent_name(raw).unwrap_or_default();
            let mut client = a["client"].clone();
            let mut model = a["model"].clone();
            let mut policy = config["policies"][raw].clone();
            if policy.is_null() {
                policy = a["policy"].clone();
            }
            for o in a["overrides"].as_array().map(Vec::as_slice).unwrap_or_default() {
                let (from, to) = (o["from"].as_u64().unwrap_or(0), o["to"].as_u64().unwrap_or(0));
                if (from..=to).contains(&slot) {
                    for (k, dst) in
                        [("client", &mut client), ("model", &mut model), ("policy", &mut policy)]
                    {
                        if !o[k].is_null() {
                            *dst = o[k].clone();
                        }
                    }
                }
            }
            json!({"agent": name, "slot": slot, "client": client, "model": model, "policy": policy})
        })
        .collect();
    let mut services = Vec::new();
    if gateway.is_some() {
        services.push("gateway");
    }
    services.extend(["world", "edge"]);
    let gw = gateway.map(|g| {
        let mut plan = json!({
            "mode": g["mode"],
            "models": g.get("models").cloned().unwrap_or_else(|| json!([])),
            "rpm": g["agent"]["rpm"],
        });
        if let Some(record_bodies) = g["record_bodies"].as_bool() {
            plan["recordBodies"] = record_bodies.into();
        }
        plan
    });
    let w = &spec["world"];
    let image = manifest.map(|m| &m["sandbox"]["image"]).filter(|i| i.is_object());
    let mut sandbox = json!({
        "kind": if spec["sandbox"]["kind"].is_null() {
            manifest.map_or(Value::Null, |m| m["sandbox"]["kind"].clone())
        } else {
            spec["sandbox"]["kind"].clone()
        },
        "runtime": image.map_or(Value::Null, |i| i["runtime"].clone()),
    });
    if !spec["sandbox"]["cpus"].is_null() {
        sandbox["cpus"] = spec["sandbox"]["cpus"].clone();
    }
    if !spec["sandbox"]["memory_mib"].is_null() {
        sandbox["memoryMib"] = spec["sandbox"]["memory_mib"].clone();
    }
    // Carry an operator-written profile statement, never infer security acceptance from kind.
    if let Some(m) = manifest {
        for k in ["profile", "resourceScope", "episodeCleanup"] {
            if let Some(v) = m["sandbox"][k].as_str() {
                sandbox[k] = v.into();
            }
        }
        for k in ["prototypeOnly", "securityAcceptance"] {
            if let Some(v) = m["sandbox"][k].as_bool() {
                sandbox[k] = v.into();
            }
        }
    }
    let mut p = json!({
        "schema": "openswarm.plan/1",
        "synthesized": true,
        "live": spec["observe"]["live"].as_bool().unwrap_or(true),
        "spec": spec["name"],
        "world": {
            "name": config["task"],
            "seed": if config["seed"].is_null() { w["seed"].clone() } else { config["seed"].clone() },
            "durationS": config["durationS"],
            "channels": config["channels"],
        },
        "agents": agents,
        "services": services,
        "sandbox": sandbox,
        "image": image.map(|i| json!({"reference": i["reference"], "digest": i["digest"]})),
        "gateway": gw,
    });
    if let Some(o) = p.as_object_mut() {
        o.retain(|_, v| !v.is_null());
    }
    p
}

/// Scrub a plan in place: every denied key dropped at any depth, every string through
/// [`event::text`](crate::event::text).
pub fn scrub(v: &mut Value) {
    crate::event::scrub_value(v);
}

fn normalize_agents(p: &mut Value) {
    if let Some(a) = p.get_mut("agents").and_then(Value::as_array_mut) {
        for x in a {
            if let Some(n) = x["agent"].as_str().and_then(agent_name) {
                x["agent"] = n.into();
            }
        }
    }
}

/// The envelope's keys: a plan key with one of these names is `x_<key>` on the `run.plan` event,
/// and the snapshot's plan restores it.
pub const ENVELOPE_KEYS: [&str; 13] = [
    "seq",
    "kind",
    "rid",
    "host",
    "t",
    "g",
    "src",
    "up",
    "guestT",
    "via",
    "claimed_origin",
    "agent",
    "slot",
];

/// The plan object as `run.plan`'s fields: every key as written, but a key the envelope owns
/// (`host`, ...) as `x_<key>`. `schema` is not an envelope key and stays `schema`.
pub fn fields(p: &Plan) -> Map<String, Value> {
    p.v.as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| {
            let k = if ENVELOPE_KEYS.contains(&k.as_str()) { format!("x_{k}") } else { k.clone() };
            (k, v.clone())
        })
        .collect()
}

/// The plan object back from a `run.plan` event's fields: each `x_<key>` of an envelope key
/// restored, everything else unchanged.
pub fn unflatten(fields: &Map<String, Value>) -> Map<String, Value> {
    fields
        .iter()
        .map(|(k, v)| match k.strip_prefix("x_") {
            Some(base) if ENVELOPE_KEYS.contains(&base) => (base.to_string(), v.clone()),
            _ => (k.clone(), v.clone()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_synthesized_plan_has_slots_and_no_key_file() {
        let config = json!({"task": "commons", "seed": 3, "agents": ["agent-1", "local/agent-2"],
            "durationS": 300.0, "channels": {"public": true}, "policies": {"agent-1": "greedy"},
            "clock": {"epochMs": 7}});
        let gateway = json!({"mode": "openai", "key_file": "/Users/x/.config/k", "models": ["m"],
            "agent": {"rpm": 30}});
        let spec = json!({"name": "n", "agents": {"client": "nanocodex", "model": "m",
            "overrides": [{"from": 2, "to": 2, "client": "echo"}]},
            "sandbox": {"kind": "apple", "cpus": 2, "memory_mib": 1024},
            "gateway": {"key_file": "~/.config/k"}, "observe": {"live": false}});
        let mut p = synthesize(&config, Some(&gateway), &spec, None);
        scrub(&mut p);
        let plan = Plan { v: p, t: Some(7) };
        assert!(!plan.live());
        assert_eq!(plan.slots(), [("agent-1".to_string(), 1), ("agent-2".to_string(), 2)]);
        assert_eq!(plan.v["agents"][1]["client"], "echo");
        assert_eq!(plan.v["agents"][0]["policy"], "greedy");
        assert!(plan.v["gateway"].get("usdTotal").is_none(), "no money caps in a plan");
        let text = plan.v.to_string();
        assert!(!text.contains("key_file") && !text.contains(".config"), "{text}");
    }

    #[test]
    fn synthesized_prototype_metadata_and_body_policy_survive_scrubbing() {
        let metadata = json!({"kind": "docker", "profile": "prototype", "prototypeOnly": true,
            "securityAcceptance": false, "resourceScope": "container", "episodeCleanup": "uid-cohort"});
        let config = json!({"task": "commons", "agents": ["agent-1"]});
        let gateway = json!({"mode": "mock", "record_bodies": true,
            "key_file": "/private/key", "endpoint": "http://private:9999"});
        let manifest = json!({"sandbox": metadata});
        let mut p = synthesize(&config, Some(&gateway), &Value::Null, Some(&manifest));
        scrub(&mut p);
        for k in [
            "kind",
            "profile",
            "prototypeOnly",
            "securityAcceptance",
            "resourceScope",
            "episodeCleanup",
        ] {
            assert_eq!(p["sandbox"][k], metadata[k]);
        }
        assert_eq!(p["gateway"]["recordBodies"], true);
        assert!(p["gateway"].get("key_file").is_none());
        assert!(p["gateway"].get("endpoint").is_none());
        // The same scrub applies to written plans and to nested metadata; no exception is made
        // for the prototype profile or for its body-recording policy.
        p["sandbox"]["key"] = "secret".into();
        p["sandbox"]["path"] = "/private/key".into();
        scrub(&mut p);
        assert!(p["sandbox"].get("key").is_none());
        assert!(p["sandbox"].get("path").is_none());
        assert_eq!(p["sandbox"]["securityAcceptance"], false);
        let unknown =
            synthesize(&config, Some(&json!({"record_bodies": "true"})), &Value::Null, None);
        assert!(unknown["gateway"].get("recordBodies").is_none());
        assert!(unknown["sandbox"].get("securityAcceptance").is_none());
    }

    #[test]
    fn synthesized_body_policy_preserves_known_booleans_and_omits_unknown_values() {
        for record_bodies in [false, true] {
            let gateway = json!({"record_bodies": record_bodies});
            let mut plan = synthesize(&Value::Null, Some(&gateway), &Value::Null, None);
            scrub(&mut plan);
            assert_eq!(plan["gateway"]["recordBodies"].as_bool(), Some(record_bodies));
        }
        for gateway in [
            json!({}),
            json!({"record_bodies": null}),
            json!({"record_bodies": "true"}),
            json!({"record_bodies": 0}),
        ] {
            let mut plan = synthesize(&Value::Null, Some(&gateway), &Value::Null, None);
            scrub(&mut plan);
            assert!(plan["gateway"].get("recordBodies").is_none(), "{gateway}");
        }
    }
}
