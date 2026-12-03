//! Development fixture adapter. Reads saved observations and explicit policy; no native mutation.
use openswarm_admission::{
    plan,
    proc::{parse_sources, AncestorText, ProcSources},
    BoundedFile, CpuRate, DiskEnforcement, FdTopology, GuestDisk, GuestRecipe, HostProfile,
    KernelHeadroom, MitigationMode, Policy, ProcessBound, RootDrive, Scratch, ServiceHeadroom,
    SiblingReservation, Topology, WorkloadManifest,
};
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs, path::Path};

const MIB: u64 = 1 << 20;
pub fn read(path: &str) -> Result<Value, Box<dyn std::error::Error>> {
    let mut raw = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(fs::File::open(path)?, (1 << 20) + 1),
        &mut raw,
    )?;
    if raw.len() > 1 << 20 {
        return Err("fixture exceeds 1 MiB".into());
    }
    Ok(serde_json::from_slice(&raw)?)
}
fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, Box<dyn std::error::Error>> {
    value[key].as_str().ok_or_else(|| format!("missing text: {key}").into())
}
fn number(value: &Value, key: &str) -> Result<u64, Box<dyn std::error::Error>> {
    value[key]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or_else(|| format!("missing positive bytes/count: {key}").into())
}
fn host(probe: &Value, policy: &Value) -> Result<HostProfile, Box<dyn std::error::Error>> {
    if probe["schema"] != "openswarm.native-host-probe.v1" || probe["guest_parent_exists"] != true {
        return Err("actual guest parent observation required".into());
    }
    let s = &probe["sources"];
    let a = s["ancestors"].as_array().ok_or("missing ancestor observations")?;
    let ancestors = a
        .iter()
        .map(|v| {
            Ok(AncestorText {
                path: text(v, "path")?,
                cpu_max: Some(text(v, "cpu_max")?),
                memory_max: Some(text(v, "memory_max")?),
                pids_max: Some(text(v, "pids_max")?),
            })
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
    let reservations: Vec<SiblingReservation> =
        serde_json::from_value(policy["sibling_cpu_reservations"].clone())?;
    let sources = ProcSources {
        cpuinfo: Some(text(s, "cpuinfo")?),
        smt_control: Some(text(s, "smt_control")?),
        online: Some(text(s, "online")?),
        cpuset_effective: Some(text(s, "cpuset_effective")?),
        ancestors: Some(ancestors),
        sibling_cpu_reservations: Some(reservations),
        meminfo: Some(text(s, "meminfo")?),
        run_root_free_bytes: Some(number(s, "run_root_free_bytes")?),
        nr_open: Some(text(s, "nr_open")?),
        file_max: Some(text(s, "file_max")?),
        pid_max: Some(text(s, "pid_max")?),
        threads_max: Some(text(s, "threads_max")?),
        loadavg: Some(text(s, "loadavg")?),
        osrelease: Some(text(s, "osrelease")?),
        vulnerabilities: Some(serde_json::from_value(s["vulnerabilities"].clone())?),
        topology: Some(Topology::GuestVisible),
        mitigation_mode: Some(MitigationMode::Development),
        physical_attested: Some(BTreeSet::new()),
    };
    Ok(HostProfile::from_facts(parse_sources(&sources)?)?)
}
fn artifact<'a>(artifacts: &'a Value, name: &str) -> Result<&'a Value, Box<dyn std::error::Error>> {
    let value = &artifacts[name];
    let hash = text(value, "sha256")?;
    if hash.len() != 64 || !hash.bytes().all(|v| v.is_ascii_digit() || (b'a'..=b'f').contains(&v)) {
        return Err(format!("{name}: exact artifact sha256 required").into());
    }
    if !Path::new(text(value, "path")?).is_absolute() {
        return Err("artifact path must be absolute".into());
    }
    number(value, "bytes")?;
    Ok(value)
}
/// The cohorts the fixture enumerates when no agent count is given: (agents, live+replay world
/// pairs).
pub const FIXTURE_COHORTS: &[(u32, u32)] =
    &[(1, 0), (3, 0), (5, 0), (50, 0), (1, 1), (3, 1), (5, 1), (50, 1)];

/// `fixture host|plan PROBE.json POLICY.json [ARTIFACTS.json [AGENTS]]`: with AGENTS, plan exactly
/// that cohort with and without its two world guests; without, the fixture cohorts.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    if !(4..=6).contains(&args.len()) {
        return Err(
            "usage: fixture host|plan PROBE.json POLICY.json [ARTIFACTS.json [AGENTS]]".into()
        );
    }
    let probe = read(&args[2])?;
    let policy_input = read(&args[3])?;
    if args[1] == "host" {
        let host = host(&probe, &policy_input)?;
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"host":host,"observed_utc":probe["observed_utc"],"guest_parent":probe["guest_parent"]})
            )?
        );
        return Ok(());
    }
    if args[1] != "plan" || args.len() < 5 {
        return Err("plan requires artifact evidence".into());
    }
    let artifacts = read(&args[4])?;
    let cohorts = match args.get(5) {
        Some(n) => {
            let n: u32 = n.parse().map_err(|_| "AGENTS must be a positive count")?;
            cohort(n)?
        }
        None => FIXTURE_COHORTS.to_vec(),
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&plans(&probe, &policy_input, &artifacts, &cohorts)?)?
    );
    Ok(())
}

/// One agent count, without and with its live and replay world guests.
pub fn cohort(agents: u32) -> Result<Vec<(u32, u32)>, Box<dyn std::error::Error>> {
    if !(1..=MAX_AGENTS).contains(&agents) {
        return Err(format!("AGENTS must be 1..={MAX_AGENTS}").into());
    }
    Ok(vec![(agents, 0), (agents, 1)])
}

/// A sanity bound on the argument only; whether the host has room for a cohort is the planner's
/// answer.
pub const MAX_AGENTS: u32 = 1000;

/// Typed admission plans for `cohorts` from one fresh probe, the reviewed policy and the kit's
/// artifact pins. Pure: reads nothing, mutates nothing. A cohort the host cannot hold is listed in
/// `unavailable_plans` with the planner's reason.
pub fn plans(
    probe: &Value,
    policy_input: &Value,
    artifacts: &Value,
    cohorts: &[(u32, u32)],
) -> Result<Value, Box<dyn std::error::Error>> {
    let host = host(probe, policy_input)?;
    let image = artifact(artifacts, "guest-image")?;
    let kernel = artifact(artifacts, "kernel")?;
    let vmm = artifact(artifacts, "firecracker")?;
    let services: ServiceHeadroom = serde_json::from_value(policy_input["services"].clone())?;
    let reserve: KernelHeadroom = serde_json::from_value(policy_input["kernel"].clone())?;
    let policy: Policy = serde_json::from_value(policy_input["policy"].clone())?;
    let agent_templated = match policy_input.get("agent_templated") {
        None => false,
        Some(value) => value.as_bool().ok_or("agent_templated must be a boolean")?,
    };
    let limits = &policy_input["helper_limits"];
    let history = number(limits, "fact_bytes_per_guest")?
        .checked_add(
            number(limits, "facts_per_guest")?.checked_mul(2048).ok_or("history overflow")?,
        )
        .and_then(|v| v.checked_add(512 * 1024))
        .and_then(|v| v.checked_mul(2))
        .ok_or("history overflow")?;
    let files = vec![
        BoundedFile { name: "kernel".into(), cap_bytes: number(kernel, "bytes")? },
        BoundedFile { name: "vmm".into(), cap_bytes: number(vmm, "bytes")? },
        BoundedFile { name: "config".into(), cap_bytes: 16 * 1024 },
        BoundedFile { name: "console".into(), cap_bytes: MIB },
        BoundedFile { name: "facts".into(), cap_bytes: history },
    ];
    // The guest recipes the run registers (policy_input["guest_recipes"], written by the host
    // workflow from the spec's sandbox and the registration profile); the fixture's own figures
    // when absent.
    let recipe_field = |role: &str,
                        key: &str,
                        default: u64|
     -> Result<u64, Box<dyn std::error::Error>> {
        match policy_input.get("guest_recipes").and_then(|r| r.get(role)).and_then(|r| r.get(key)) {
            None => Ok(default),
            Some(v) => v.as_u64().filter(|n| (1..=1 << 20).contains(n)).ok_or_else(|| {
                format!("guest_recipes.{role}.{key} must be an integer in 1..=1048576").into()
            }),
        }
    };
    let agent = GuestRecipe {
        vcpus: u32::try_from(recipe_field("agent", "vcpus", 1)?)?,
        cpu: CpuRate {
            quota_us: recipe_field("agent", "cpu_quota_us", 50_000)?,
            period_us: 100_000,
        },
        guest_memory_bytes: recipe_field("agent", "guest_memory_mib", 1024)? * MIB,
        vmm_overhead_bytes: recipe_field("agent", "vmm_overhead_mib", 256)? * MIB,
        pids: 64,
        nofile: 256,
        fd_topology: FdTopology::Processes {
            count: 1,
            bound: ProcessBound::SeccompFilterDeniesProcessCreation,
        },
        disk: GuestDisk {
            root_drive: RootDrive::SharedReadOnly { image_bytes: number(image, "bytes")? },
            scratch: Scratch::GuestTmpfsBoundedByVm,
            host_files: files,
        },
    };
    let mut world = GuestRecipe {
        guest_memory_bytes: recipe_field("world", "guest_memory_mib", 512)? * MIB,
        cpu: CpuRate {
            quota_us: recipe_field("world", "cpu_quota_us", 50_000)?,
            period_us: 100_000,
        },
        vmm_overhead_bytes: recipe_field("world", "vmm_overhead_mib", 256)? * MIB,
        ..agent.clone()
    };
    if let Some(bundle) = artifacts.get("world-bundle") {
        artifact(artifacts, "world-bundle")?;
        world
            .disk
            .host_files
            .push(BoundedFile { name: "bundle".into(), cap_bytes: number(bundle, "bytes")? });
    } else if policy_input["registered_builtin_world"] != true {
        return Err("custom world requires exact bundle evidence".into());
    }
    let mut plans = Vec::new();
    let mut unavailable = Vec::new();
    let world_image = artifacts.get("world-image");
    if let Some(image) = world_image {
        artifact(artifacts, "world-image")?;
        world.disk.root_drive = RootDrive::SharedReadOnly { image_bytes: number(image, "bytes")? };
    }
    for &(agents, worlds) in cohorts {
        if worlds > 0 && world_image.is_none() {
            unavailable.push(json!({"agents":agents,"worlds":worlds*2,"reason":"verified world-capable image unavailable; diagnostic agent image cannot establish world readiness"}));
            continue;
        }
        let manifest = WorkloadManifest {
            agents,
            agent_templated,
            agent_recipe: agent.clone(),
            live_world_guests: worlds,
            replay_world_guests: worlds,
            world_recipe: world.clone(),
        };
        // NativeFactory retains one sealed cache per Config in addition to each guest's
        // private copy. Charge those shared immutable files once to the root helper.
        let mut service_plan = services.clone();
        let DiskEnforcement::BoundedFiles(shared_files) = &mut service_plan.helper.disk else {
            return Err("fixture helper storage must name its bounded files".into());
        };
        let mut sealed = vec!["guest-image", "kernel", "firecracker", "jailer", "ip"];
        if worlds > 0 {
            sealed.push("world-image");
            if artifacts.get("world-bundle").is_some() {
                sealed.push("world-bundle");
            }
        }
        for name in sealed {
            let file = artifact(artifacts, name)?;
            let label = format!("sealed-{name}");
            if shared_files.iter().any(|existing| existing.name == label) {
                return Err(format!("duplicate shared helper charge: {label}").into());
            }
            shared_files.push(BoundedFile { name: label, cap_bytes: number(file, "bytes")? });
        }
        let name = format!("{agents}-agents-{}-worlds", worlds * 2);
        match plan(&host, &policy, &manifest, &service_plan, &reserve) {
            Ok(admitted) => {
                plans.push(json!({"name":name,"manifest":manifest,"services":service_plan,"admission":admitted}))
            }
            Err(error) => unavailable.push(json!({"name":name,"reason":error.to_string()})),
        }
    }
    Ok(json!({
        "schema":"openswarm.native-fixture-plans.v1","observed_utc":probe["observed_utc"],
        "host":host,"artifacts":artifacts,"service_policy":services,"kernel":reserve,
        "helper_limits":limits,"plans":plans,"unavailable_plans":unavailable,
        "enforcement_status":"planned registration; service cgroups and disk writer bounds need launch readback",
    }))
}
