//! Diagnostic-only typed helper configuration; prints validation outcome without launching
//! anything.
use openswarm_lifecycle::{
    config::{Artifact, Config, Limits, Recipe, SocketSlot},
    protocol::{RecipeDigest, Role},
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::PathBuf};
fn read(path: &str) -> Result<Value, Box<dyn std::error::Error>> {
    let mut b = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(fs::File::open(path)?, (1 << 20) + 1),
        &mut b,
    )?;
    if b.len() > 1 << 20 {
        return Err("input exceeds1MiB".into());
    }
    Ok(serde_json::from_slice(&b)?)
}
fn artifact(
    v: &Value,
    name: &str,
    file: Option<&str>,
) -> Result<Artifact, Box<dyn std::error::Error>> {
    let a = &v[name];
    let path = PathBuf::from(a["path"].as_str().ok_or("artifact path missing")?);
    Ok(Artifact {
        file: file.map(str::to_owned).unwrap_or(
            path.file_name().ok_or("basename")?.to_str().ok_or("utf8 filename")?.to_owned(),
        ),
        sha256: serde_json::from_value(a["sha256"].clone())?,
        max_bytes: a["bytes"].as_u64().ok_or("artifact bytes missing")?,
    })
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    if !(3..=5).contains(&args.len()) {
        return Err("usage: config ADMISSION.json ARTIFACTS.json [RUN_SUFFIX [--serial-starts|--fault-probe]]".into());
    }
    let serial_starts = args.get(4).is_some_and(|s| s == "--serial-starts");
    let fault_probe = args.get(4).is_some_and(|s| s == "--fault-probe");
    if args.len() == 5 && !serial_starts && !fault_probe {
        return Err("only --serial-starts or --fault-probe may follow RUN_SUFFIX".into());
    }
    let admission = read(&args[1])?;
    let artifacts = read(&args[2])?;
    let agents = admission["counts"]["agents"].as_u64().ok_or("count missing")?;
    if ![1, 3, 50].contains(&agents) ||
        admission["counts"]["live_world_guests"] != 0 ||
        admission["counts"]["replay_world_guests"] != 0 ||
        artifacts["diagnostic_only"] != true
    {
        return Err("diagnostic 1+0, 3+0 or 50+0 only".into());
    }
    if fault_probe && agents != 3 {
        return Err("fault probe requires exactly three diagnostic agents".into());
    }
    let suffix = args.get(3).map(String::as_str).unwrap_or("");
    if args.len() >= 4 &&
        (suffix.is_empty() ||
            suffix.len() > 16 ||
            !suffix.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)))
    {
        return Err("run suffix must be 1..=16 ASCII letters, digits, underscore or dash".into());
    }
    let run =
        if suffix.is_empty() { format!("diag{agents}") } else { format!("diag{agents}-{suffix}") };
    let launches: RecipeDigest = serde_json::from_value(artifacts["launches_digest"].clone())?;
    let episode_timeout = match (agents, serial_starts, fault_probe) {
        (3, _, true) => "120",
        (50, true, _) => "600",
        (50, false, _) => "480",
        _ => "30",
    };
    let settings: BTreeMap<String, String> = [
        ("client", "scripted"),
        ("policy", "greedy"),
        ("episodes", "1"),
        ("episode_timeout_s", episode_timeout),
        ("pids", "64"),
        ("nofile", "256"),
        ("fsize_mib", "16"),
        ("mem_mib", "256"),
        ("cpu_quota", "50000 100000"),
        ("work_mib", "32"),
        ("tmp_mib", "32"),
        ("linger_s", "10"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect();
    let recipes = (1..=agents)
        .map(|i| {
            Ok(Recipe {
                participant: format!("agent-{i}"),
                role: Role::Agent,
                cpus: 1,
                memory_mib: 1024,
                settings: settings.clone(),
                rootfs: artifact(&artifacts, "guest-image", None)?,
                bundle: None,
                upstream_port: 4000,
                single_connection: false,
                launches_digest: launches.clone(),
                upstream: SocketSlot {
                    path: format!("/run/openswarm/{run}/edges/edge-{i}.sock").into(),
                    uid: 2002,
                },
            })
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    let config = Config {
        protocol: "openswarm.lifecycle.config.v1".into(),
        run: run.clone(),
        coordinator_uid: 2001,
        endpoint_gid: 2001,
        service_uids: vec![2002, 2003, 2004, 2005, 2006],
        witness_uid: 2005,
        witness_gid: 2005,
        socket_dir: format!("/run/openswarm/{run}/lifecycle").into(),
        state_dir: format!("/var/lib/openswarm/{run}/helper").into(),
        evidence_dir: format!("/var/lib/openswarm/{run}/evidence").into(),
        artifact_dir: "/opt/openswarm-rust/artifacts".into(),
        jail_base: format!("/srv/{run}").into(),
        firecracker: artifact(&artifacts, "firecracker", None)?,
        jailer: artifact(&artifacts, "jailer", None)?,
        kernel: artifact(&artifacts, "kernel", None)?,
        ip: artifact(&artifacts, "ip", None)?,
        admission: Some(serde_json::from_value(admission)?),
        templates: None,
        limits: Limits {
            guests: agents as usize,
            concurrent_starts: if agents == 50 && !serial_starts { 8 } else { 1 },
            requests: 128,
            facts_per_guest: 4000,
            fact_bytes_per_guest: 8 << 20,
            fact_bytes_total: 64 << 20,
        },
        recipes,
    };
    let validation = config.validate().err().map(|e| e.to_string());
    let public = config.recipes.iter().map(|r| config.public(r)).collect::<Result<Vec<_>, _>>()?;
    println!(
        "{}",
        serde_json::to_string_pretty(
            &json!({"diagnostic_only":true,"config":config,"public_recipes":public,"config_digest":config.digest()?,"validation_error":validation,"typed_validation_passed":validation.is_none(),"ready_for_start":false,"scope":"host+agent guest diagnostic; no Witness/world E2E; independent guest review and fresh native resource/readback checks are required before START"})
        )?
    );
    Ok(())
}
