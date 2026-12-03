//! The native controller and registration as a user runs them (docs/RUST_NATIVE_CONTROLLER.md).
//! The portable tests prove refusal paths and the dry-run registration through the real binary;
//! the client journey against a root-registered fixture is `#[ignore]` and runs on the Linux
//! worker with `OPENSWARM_NATIVE_DEPLOYMENT` set (registration as root is out of reach here).

use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};

const SPEC: &str = "name = \"native-two\"\n[world]\nname = \"market\"\nduration_s = 30\n[agents]\ncount = 2\nclient = \"nanocodex\"\nmodel = \"mock\"\n[gateway]\nmode = \"mock\"\n[sandbox]\nkind = \"firecracker\"\nstart_parallel = 2\n";

/// C8's worked example host admitted for this fixture, through the admission crate itself.
fn admitted(agents: u32) -> openswarm_admission::AdmittedPlan {
    use std::collections::{BTreeMap, BTreeSet};

    use openswarm_admission::*;
    const MIB: u64 = 1 << 20;
    const KERNEL: &str = "6.8.0-142-generic";
    let rate = |quota_us: u64| CpuRate { quota_us, period_us: 100_000 };
    let file = |name: &str, mib: u64| BoundedFile { name: name.to_string(), cap_bytes: mib * MIB };
    let facts = HostFacts {
        physical_cores: Some(16),
        smt: Some(Smt::Enabled),
        topology: Some(Topology::GuestVisible),
        online_cpus: Some(32),
        cpuset_effective_cpus: Some(32),
        ancestors: Some(vec![AncestorLimits {
            path: "/firecracker".into(),
            cpu_max: CpuMax { quota: Limit::Max, period_us: 100_000 },
            memory_max: Limit::Max,
            pids_max: Limit::Max,
        }]),
        sibling_cpu_reservations: Some(vec![]),
        mem_total_bytes: Some(128 << 30),
        run_root_free_bytes: Some(200 << 30),
        nr_open: Some(1_048_576),
        file_max: Some(8_388_608),
        pid_max: Some(4_194_304),
        threads_max: Some(1_031_486),
        tasks_in_use: Some(1_200),
        kernel_release: Some(KERNEL.into()),
        mitigation: Some(MitigationState {
            mode: MitigationMode::Development,
            kernel_vulnerabilities: BTreeMap::from([
                ("spectre_v2".to_string(), "Mitigation: Enhanced / Automatic IBRS".to_string()),
                (
                    "mmio_stale_data".to_string(),
                    "Vulnerable: Clear CPU buffers attempted, no microcode".to_string(),
                ),
            ]),
            physical_attested: BTreeSet::new(),
        }),
    };
    let host = HostProfile::from_facts(facts).unwrap();
    let policy = Policy {
        reviewed_kernel_releases: BTreeSet::from([KERNEL.to_string()]),
        cpu_overcommit: 1,
    };
    let disk = |output_mib: u64| GuestDisk {
        root_drive: RootDrive::ReadOnlyCopy { image_bytes: 64 * MIB },
        scratch: Scratch::GuestTmpfsBoundedByVm,
        host_files: vec![file("console", 1), file("facts", 1), file("output", output_mib)],
    };
    let recipe = GuestRecipe {
        vcpus: 1,
        cpu: rate(50_000),
        guest_memory_bytes: 1024 * MIB,
        vmm_overhead_bytes: 256 * MIB,
        pids: 64,
        nofile: 256,
        fd_topology: FdTopology::Processes {
            count: 1,
            bound: ProcessBound::SeccompFilterDeniesProcessCreation,
        },
        disk: disk(64),
    };
    let manifest = WorkloadManifest {
        agents,
        agent_recipe: recipe.clone(),
        live_world_guests: 1,
        replay_world_guests: 1,
        world_recipe: GuestRecipe { guest_memory_bytes: 512 * MIB, disk: disk(256), ..recipe },
        agent_templated: false,
    };
    let service = |name: &str, quota_us: u64, memory_mib: u64, pids: u64, nofile: u64, mib: u64| {
        Reservation {
            cgroup: format!("/openswarm-services/{name}"),
            cpu: rate(quota_us),
            memory_bytes: memory_mib * MIB,
            pids,
            nofile,
            fd_topology: FdTopology::PidsTimesNofile,
            disk: DiskEnforcement::BoundedFiles(vec![file("log", mib)]),
        }
    };
    let services = ServiceHeadroom {
        edge: service("edge", 100_000, 1024, 128, 4096, 256),
        world: service("world", 100_000, 1024, 128, 1024, 256),
        gateway: service("gateway", 100_000, 1024, 128, 4096, 256),
        witness: service("witness", 50_000, 1024, 64, 1024, 256),
        coordinator: service("coordinator", 50_000, 512, 64, 1024, 64),
        observer: service("observer", 50_000, 512, 64, 1024, 256),
        helper: service("helper", 100_000, 512, 256, 8192, 64),
    };
    let kernel = KernelHeadroom {
        cpu: rate(100_000),
        memory_bytes: 4096 * MIB,
        pids: 1024,
        fds: 65_536,
        disk_bytes: 1024 * MIB,
    };
    plan(&host, &policy, &manifest, &services, &kernel).unwrap()
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("osw-native-cli-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn openswarm(args: &[&str], cwd: &Path) -> (Option<i32>, String, String) {
    let o =
        Command::new(env!("CARGO_BIN_EXE_openswarm")).args(args).current_dir(cwd).output().unwrap();
    (
        o.status.code(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn registration(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    for (n, name) in [
        "openswarm",
        "vmlinux",
        "firecracker",
        "jailer",
        "agent-12b9dce.ext4",
        "world-m3.ext4",
        "ip",
        "nanocodex-30b36413",
    ]
    .iter()
    .enumerate()
    {
        std::fs::write(dir.join("bin").join(name), format!("artifact {n}")).unwrap();
    }
    std::fs::write(dir.join("spec.toml"), SPEC).unwrap();
    std::fs::write(dir.join("admission.json"), serde_json::to_vec_pretty(&admitted(2)).unwrap())
        .unwrap();
    let example = include_str!("../../../../native/registration.example.toml");
    let text = example
        .replace(
            "/usr/libexec/openswarm/openswarm\"",
            &format!("{}/bin/openswarm\"", dir.display()),
        )
        .replace("/usr/libexec/openswarm/vmlinux", &format!("{}/bin/vmlinux", dir.display()))
        .replace(
            "/usr/libexec/openswarm/firecracker",
            &format!("{}/bin/firecracker", dir.display()),
        )
        .replace("/usr/libexec/openswarm/jailer", &format!("{}/bin/jailer", dir.display()))
        .replace(
            "/usr/libexec/openswarm/agent-12b9dce.ext4",
            &format!("{}/bin/agent-12b9dce.ext4", dir.display()),
        )
        .replace("/usr/libexec/openswarm/ip", &format!("{}/bin/ip", dir.display()))
        .replace(
            "/usr/libexec/openswarm/world-m3.ext4",
            &format!("{}/bin/world-m3.ext4", dir.display()),
        )
        .replace(
            "/opt/openswarm-rust/build/pinned-clients/nanocodex-30b36413",
            &format!("{}/bin/nanocodex-30b36413", dir.display()),
        )
        .replace("/etc/openswarm/specs/native-two.toml", &format!("{}/spec.toml", dir.display()))
        .replace(
            "/etc/openswarm/admission/run-1.json",
            &format!("{}/admission.json", dir.display()),
        )
        .replace("FILL-FROM-ROOT-IMAGE-PINS", &"07".repeat(32));
    let path = dir.join("registration.toml");
    std::fs::write(&path, text).unwrap();
    path
}

#[test]
fn account_setup_profiling_preserves_stdout_and_artifact_refusal() {
    let dir = scratch("account-profile");
    let reg = registration(&dir);
    let invoke = |profile: bool| {
        Command::new(env!("CARGO_BIN_EXE_openswarm"))
            .args(["native", "accounts", "--input", reg.to_str().unwrap()])
            .env("OPENSWARM_SETUP_PROFILE", if profile { "1" } else { "0" })
            .current_dir(&dir)
            .output()
            .unwrap()
    };
    let plain = invoke(false);
    let profiled = invoke(true);
    assert!(plain.status.success());
    assert!(profiled.status.success());
    assert_eq!(plain.stdout, profiled.stdout, "bootstrap consumes identical account lines");
    assert!(plain.stderr.is_empty());
    let stderr = String::from_utf8(profiled.stderr).unwrap();
    let rows: Vec<Vec<&str>> =
        stderr.lines().map(|line| line.split_whitespace().collect()).collect();
    assert_eq!(rows.len(), 3);
    for (row, name) in
        rows.iter().zip(["accounts.inputs", "accounts.hash-artifacts", "accounts.plan"])
    {
        assert_eq!(row.len(), 4);
        assert_eq!(row[0], "OSW_SETUP_V1");
        assert_eq!(row[1], name);
        assert!(row[2].parse::<u128>().is_ok());
        assert_eq!(row[3], "ok");
    }
    std::fs::remove_file(dir.join("bin/vmlinux")).unwrap();
    let plain = invoke(false);
    let profiled = invoke(true);
    assert!(!plain.status.success());
    assert_eq!(plain.status.code(), profiled.status.code());
    assert_eq!(plain.stdout, profiled.stdout);
    let stderr = String::from_utf8(profiled.stderr).unwrap();
    let ordinary_error = stderr
        .lines()
        .filter(|line| !line.starts_with("OSW_SETUP_V1 "))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(ordinary_error, String::from_utf8(plain.stderr).unwrap().trim_end());
    assert!(stderr
        .lines()
        .any(|line| line.starts_with("OSW_SETUP_V1 accounts.hash-artifacts ") &&
            line.ends_with(" failed")));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn kit_setup_profiling_preserves_verification_and_preparation_refusals() {
    let dir = scratch("kit-profile");
    for (operation, args) in [
        ("kit.verify", vec!["native", "kit", "verify", "missing", "--digest", "00"]),
        (
            "kit.prepare",
            vec![
                "native",
                "kit",
                "prepare",
                "missing",
                "--digest",
                "00",
                "--spec",
                "spec.toml",
                "--admission",
                "admission.json",
                "--run-id",
                "run-1",
                "--out",
                "prepared",
            ],
        ),
    ] {
        let invoke = |profile: bool| {
            Command::new(env!("CARGO_BIN_EXE_openswarm"))
                .args(&args)
                .env("OPENSWARM_SETUP_PROFILE", if profile { "1" } else { "0" })
                .current_dir(&dir)
                .output()
                .unwrap()
        };
        let plain = invoke(false);
        let profiled = invoke(true);
        assert!(!plain.status.success());
        assert_eq!(plain.status.code(), profiled.status.code());
        assert_eq!(plain.stdout, profiled.stdout);
        let stderr = String::from_utf8(profiled.stderr).unwrap();
        let spans: Vec<_> =
            stderr.lines().filter(|line| line.starts_with("OSW_SETUP_V1 ")).collect();
        assert_eq!(spans.len(), 1, "{stderr}");
        assert!(spans[0].starts_with(&format!("OSW_SETUP_V1 {operation} ")));
        assert!(spans[0].ends_with(" failed"));
        let ordinary_error = stderr
            .lines()
            .filter(|line| !line.starts_with("OSW_SETUP_V1 "))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(ordinary_error, String::from_utf8(plain.stderr).unwrap().trim_end());
    }
    assert!(!dir.join("prepared").exists());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_firecracker_spec_without_a_deployment_is_refused_with_no_fallback() {
    let dir = scratch("nofallback");
    std::fs::write(dir.join("spec.toml"), SPEC).unwrap();
    let (code, _, err) = openswarm(&["run", "spec.toml", "--runs", "runs"], &dir);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("needs a registered deployment") && err.contains("no fallback"), "{err}");
    assert!(!dir.join("runs").exists(), "no run directory is made for a refused native run");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_deployment_run_is_refused_with_typed_evidence_before_any_service_starts() {
    let dir = scratch("refused");
    std::fs::write(dir.join("spec.toml"), SPEC).unwrap();
    // a user-owned descriptor from the dry run: never root-owned, so admission refuses it
    let reg = registration(&dir);
    let out = dir.join("plan");
    let (code, _, err) = openswarm(
        &["native", "plan", "--input", reg.to_str().unwrap(), "--out", out.to_str().unwrap()],
        &dir,
    );
    assert_eq!(code, Some(0), "{err}");
    let descriptor = out.join("etc/openswarm/deployments/run-1/deployment.json");
    assert!(descriptor.is_file());
    let evidence = dir.join("evidence");
    let (code, _, err) = openswarm(
        &[
            "run",
            "--deployment",
            descriptor.to_str().unwrap(),
            "--evidence",
            evidence.to_str().unwrap(),
            "spec.toml",
        ],
        &dir,
    );
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("openswarm run: refused: "), "{err}");
    let files: Vec<PathBuf> = walk(&evidence);
    assert_eq!(files.len(), 1, "{files:?}");
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
    assert_eq!(v["outcome"], "refused");
    let refusal = v["refusal"]["refusal"].as_str().unwrap();
    if cfg!(target_os = "linux") {
        assert_eq!(refusal, "descriptor", "{v}");
        let owner = std::fs::metadata(&dir).unwrap().uid();
        assert_ne!(owner, 0, "the refusal fixture must be unprivileged");
        // The sealed reader can reject a user-owned ancestor before reaching the descriptor.
        assert!(
            v["message"].as_str().unwrap().ends_with(&format!("owned by UID {owner}, expected 0")),
            "{v}"
        );
    } else {
        assert_eq!(refusal, "platform", "{v}");
    }
    assert!(files[0].starts_with(evidence.join("unregistered")));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_host_process_spec_under_a_deployment_is_refused() {
    // the descriptor is read first (platform, then ownership), so the HostProc refusal is proven
    // at the admission predicate's unit test; here the CLI refuses before any process exists
    let dir = scratch("hostproc");
    std::fs::write(
        dir.join("spec.toml"),
        SPEC.replace("kind = \"firecracker\"", "kind = \"process\"\nreason = \"dev\""),
    )
    .unwrap();
    let (code, _, err) =
        openswarm(&["run", "--deployment", "/nonexistent/deployment.json", "spec.toml"], &dir);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("native profile requires sandbox.kind = firecracker"), "{err}");
    assert!(!dir.join("runs").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn registration_dry_run_renders_the_fixture_and_root_is_required_to_apply() {
    let dir = scratch("plan");
    let reg = registration(&dir);
    let out = dir.join("plan");
    let (code, stdout, err) = openswarm(
        &["native", "plan", "--input", reg.to_str().unwrap(), "--out", out.to_str().unwrap()],
        &dir,
    );
    assert_eq!(code, Some(0), "{err}");
    let listed: Vec<&str> = stdout.lines().collect();
    assert!(
        listed.iter().any(|l| l.ends_with("etc/systemd/system/openswarm-run-1-helper.service")),
        "{stdout}"
    );
    assert!(listed.iter().any(|l| l.ends_with("etc/tmpfiles.d/openswarm-run-1.conf")), "{stdout}");
    assert!(!listed.iter().any(|l| l.contains("secrets")), "{stdout}");
    for (name, _) in walk(&out)
        .iter()
        .filter_map(|p| p.file_name().map(|n| (n.to_string_lossy().into_owned(), p.clone())))
    {
        assert!(!name.ends_with(".socket"), "no socket activation: {name}");
    }
    let unit = std::fs::read_to_string(out.join("etc/systemd/system/openswarm-run-1-edge.service"))
        .unwrap();
    assert!(!unit.contains("ListenStream="));
    assert!(unit.contains("User=openswarm-edge"));
    let edge: serde_json::Value = serde_json::from_slice(
        &std::fs::read(out.join("etc/openswarm/deployments/run-1/edge.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(edge["auth"]["profile"], "native-linux");
    assert_eq!(edge["auth"]["relay"], "root-helper");
    assert_eq!(edge["auth"]["edge_gid"], 2002);
    let gw: serde_json::Value = serde_json::from_slice(
        &std::fs::read(out.join("etc/openswarm/deployments/run-1/gateway.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(gw["secrets"]["policy"], "native");
    assert_eq!(gw["peers"]["profile"], "native");
    // inspect the rendered descriptor with the development trust (it is user-owned)
    let descriptor = out.join("etc/openswarm/deployments/run-1/deployment.json");
    let (code, stdout, _) =
        openswarm(&["native", "inspect", "--development", descriptor.to_str().unwrap()], &dir);
    assert_eq!(code, Some(0));
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["recipes"], 4);
    assert_eq!(v["edge_slots"], 2);
    assert_eq!(v["file"]["trust"], "development");
    // the native trust refuses the same user-owned file
    let (code, stdout, _) = openswarm(&["native", "inspect", descriptor.to_str().unwrap()], &dir);
    assert_eq!(code, Some(1), "{stdout}");
    // accounts for bootstrap.sh
    let (code, stdout, _) =
        openswarm(&["native", "accounts", "--input", reg.to_str().unwrap()], &dir);
    assert_eq!(code, Some(0));
    assert!(
        stdout.contains("user openswarm-controller 2001 openswarm-controller 2001\n"),
        "{stdout}"
    );
    assert!(stdout.contains("member osw-run-1-lc openswarm-controller\n"), "{stdout}");
    // register itself refuses this user before opening anything
    let (code, _, err) = openswarm(&["native", "register", "--input", reg.to_str().unwrap()], &dir);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("root only"), "{err}");
    assert!(!Path::new("/etc/openswarm/deployments/run-1").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn native_kit_forks_a_run_without_copying_keys_or_rebuilding_artifacts() {
    let dir = scratch("kit-reuse");
    let reg = kit_registration(&dir);
    // Packing does not read the previous spec, admission, or provider key.
    let mut input: toml::Value = toml::from_str(&std::fs::read_to_string(&reg).unwrap()).unwrap();
    input["gateway"]
        .as_table_mut()
        .unwrap()
        .insert("provider_key_source".into(), "/unreadable/operator-key".into());
    std::fs::write(&reg, toml::to_string(&input).unwrap()).unwrap();
    let (code, output, err) = openswarm(
        &[
            "native",
            "kit",
            "pack",
            "--input",
            reg.to_str().unwrap(),
            "--source-revision",
            &"a".repeat(40),
            "--out",
            "kit",
        ],
        &dir,
    );
    assert_eq!(code, Some(0), "{err}");
    let packed: serde_json::Value = serde_json::from_str(&output).unwrap();
    let digest = packed["kit_digest"].as_str().unwrap();
    let kit = dir.join("kit");
    let manifest_before = std::fs::read(kit.join("kit.json")).unwrap();
    assert!(!String::from_utf8_lossy(&manifest_before).contains("operator-key"));
    let artifact_before = std::fs::metadata(kit.join("artifacts/guest-image")).unwrap();
    let (code, _, err) = openswarm(
        &[
            "native",
            "kit",
            "fork",
            "spec.toml",
            "--out",
            "fork.toml",
            "--name",
            "larger",
            "--agents",
            "3",
            "--episodes",
            "2",
            "--model",
            "gpt-6-luna",
        ],
        &dir,
    );
    assert_eq!(code, Some(0), "{err}");
    let fork = openswarm_proto::spec::SwarmSpec::from_toml(
        &std::fs::read_to_string(dir.join("fork.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(fork.agents.count, 3);
    assert_eq!(fork.agents.episodes, 2);
    assert_eq!(fork.agents.model.as_deref(), Some("gpt-6-luna"));
    assert_eq!(fork.gateway.mode.as_deref(), Some("mock"));
    std::fs::write(dir.join("fresh-admission.json"), serde_json::to_vec(&admitted(3)).unwrap())
        .unwrap();
    let (code, output, err) = openswarm(
        &[
            "native",
            "kit",
            "prepare",
            "kit",
            "--digest",
            digest,
            "--spec",
            "fork.toml",
            "--admission",
            "fresh-admission.json",
            "--run-id",
            "fork-3",
            "--out",
            "prepared",
        ],
        &dir,
    );
    assert_eq!(code, Some(0), "{err}");
    let prepared: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_eq!(prepared["prepared"], true);
    assert_eq!(prepared["registered"], false);
    assert_eq!(prepared["native_acceptance"], false);
    let rendered: toml::Value =
        toml::from_str(&std::fs::read_to_string(dir.join("prepared/registration.toml")).unwrap())
            .unwrap();
    assert_eq!(rendered["run_id"].as_str(), Some("fork-3"));
    assert_eq!(
        rendered["artifacts"]["guest-image"].as_str(),
        kit.canonicalize().unwrap().join("artifacts/guest-image").to_str()
    );
    assert_eq!(std::fs::read(kit.join("kit.json")).unwrap(), manifest_before);
    assert_eq!(
        std::fs::metadata(kit.join("artifacts/guest-image")).unwrap().modified().unwrap(),
        artifact_before.modified().unwrap()
    );
    // The generated registration goes through the actual existing native planner.
    let (code, _, err) = openswarm(
        &["native", "plan", "--input", "prepared/registration.toml", "--out", "dry-run"],
        &dir,
    );
    assert_eq!(code, Some(0), "{err}");
    let descriptor: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dir.join("dry-run/etc/openswarm/deployments/fork-3/deployment.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(descriptor["recipes"].as_object().unwrap().len(), 5);
    // Old runs and kits are never replaced, even if the caller repeats a command.
    let (code, _, _) = openswarm(
        &[
            "native",
            "kit",
            "prepare",
            "kit",
            "--digest",
            digest,
            "--spec",
            "fork.toml",
            "--admission",
            "fresh-admission.json",
            "--run-id",
            "fork-3",
            "--out",
            "prepared",
        ],
        &dir,
    );
    assert_eq!(code, Some(1));
    // Real-provider preparation records only the operator's path. A missing key is not read.
    let mut real = fork;
    real.gateway.mode = Some("openai".into());
    real.gateway.models = vec!["gpt-6-luna".into()];
    std::fs::write(dir.join("real.toml"), toml::to_string(&real).unwrap()).unwrap();
    let absent_key = dir.join("absent-provider-key");
    assert!(!absent_key.exists());
    let (code, output, error) = openswarm(
        &[
            "native",
            "kit",
            "prepare",
            "kit",
            "--digest",
            digest,
            "--spec",
            "real.toml",
            "--admission",
            "fresh-admission.json",
            "--run-id",
            "fork-real",
            "--out",
            "real-prepared",
            "--provider-key-source",
            absent_key.to_str().unwrap(),
        ],
        &dir,
    );
    assert_eq!(code, Some(0), "{error}");
    assert!(!format!("{output}{error}").contains("absent-provider-key"));
    assert!(!absent_key.exists());
    let real_registration: toml::Value = toml::from_str(
        &std::fs::read_to_string(dir.join("real-prepared/registration.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(real_registration["gateway"]["provider_key_source"].as_str(), absent_key.to_str());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn native_kit_refuses_unpinned_changed_aliased_or_incomplete_artifacts() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let dir = scratch("kit-refusals");
    let reg = kit_registration(&dir);
    let (code, output, err) = openswarm(
        &[
            "native",
            "kit",
            "pack",
            "--input",
            reg.to_str().unwrap(),
            "--source-revision",
            &"b".repeat(40),
            "--out",
            "kit",
        ],
        &dir,
    );
    assert_eq!(code, Some(0), "{err}");
    let packed: serde_json::Value = serde_json::from_str(&output).unwrap();
    let digest = packed["kit_digest"].as_str().unwrap();
    let check = |pin: &str| openswarm(&["native", "kit", "verify", "kit", "--digest", pin], &dir);
    assert_eq!(check(digest).0, Some(0));
    assert_eq!(check(&"0".repeat(64)).0, Some(1));
    let artifact = dir.join("kit/artifacts/guest-image");
    let original = std::fs::read(&artifact).unwrap();
    std::fs::hard_link(&artifact, dir.join("alias")).unwrap();
    assert_eq!(check(digest).0, Some(1));
    std::fs::remove_file(dir.join("alias")).unwrap();
    std::fs::set_permissions(&artifact, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(check(digest).0, Some(1));
    std::fs::write(&artifact, b"changed").unwrap();
    std::fs::set_permissions(&artifact, std::fs::Permissions::from_mode(0o444)).unwrap();
    assert_eq!(check(digest).0, Some(1));
    std::fs::remove_file(&artifact).unwrap();
    std::fs::write(dir.join("outside"), original).unwrap();
    symlink(dir.join("outside"), &artifact).unwrap();
    assert_eq!(check(digest).0, Some(1));
    std::fs::remove_file(dir.join("kit/kit.json")).unwrap();
    assert_eq!(check(digest).0, Some(1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn native_spec_forks_refuse_removed_caps_overwrites_or_zero_episodes() {
    let dir = scratch("fork-refusals");
    // money caps were removed: a spec naming one is refused as an unknown field
    let capped = SPEC.replace("[sandbox]", "usd_per_agent = \"0.25\"\n[sandbox]");
    assert!(openswarm_proto::spec::SwarmSpec::from_toml(&capped).is_err());
    std::fs::write(dir.join("spec.toml"), SPEC).unwrap();
    let args = [
        "native",
        "kit",
        "fork",
        "spec.toml",
        "--out",
        "fork.toml",
        "--name",
        "fork",
        "--agents",
        "5",
    ];
    let (code, _, err) = openswarm(&args, &dir);
    assert_eq!(code, Some(0), "{err}");
    let result = std::fs::read(dir.join("fork.toml")).unwrap();
    let fork =
        openswarm_proto::spec::SwarmSpec::from_toml(std::str::from_utf8(&result).unwrap()).unwrap();
    assert_eq!(fork.agents.count, 5);
    assert_eq!(openswarm(&args, &dir).0, Some(1));
    assert_eq!(std::fs::read(dir.join("fork.toml")).unwrap(), result);
    let (code, _, _) = openswarm(
        &[
            "native",
            "kit",
            "fork",
            "spec.toml",
            "--out",
            "bad.toml",
            "--name",
            "bad",
            "--episodes",
            "0",
        ],
        &dir,
    );
    assert_eq!(code, Some(1));
    assert!(!dir.join("bad.toml").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

fn kit_registration(dir: &Path) -> PathBuf {
    let path = registration(dir);
    let mut input: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for name in ["witness", "lifecycle-helper"] {
        let artifact = dir.join("bin").join(name);
        std::fs::write(&artifact, format!("test artifact {name}")).unwrap();
        input["artifacts"]
            .as_table_mut()
            .unwrap()
            .insert(name.into(), artifact.to_string_lossy().into_owned().into());
    }
    std::fs::write(&path, toml::to_string(&input).unwrap()).unwrap();
    path
}

#[test]
fn native_kit_requires_all_service_artifacts_and_fresh_workload_admission() {
    let dir = scratch("kit-admission");
    let reg = kit_registration(&dir);
    let original = std::fs::read_to_string(&reg).unwrap();
    for missing in ["world-image", "witness", "lifecycle-helper"] {
        let mut input: toml::Value = toml::from_str(&original).unwrap();
        input["artifacts"].as_table_mut().unwrap().remove(missing);
        std::fs::write(&reg, toml::to_string(&input).unwrap()).unwrap();
        let (code, _, error) = openswarm(
            &[
                "native",
                "kit",
                "pack",
                "--input",
                reg.to_str().unwrap(),
                "--source-revision",
                &"c".repeat(40),
                "--out",
                "kit",
            ],
            &dir,
        );
        assert_eq!(code, Some(1), "{error}");
        assert!(error.contains("portable kit needs explicit"), "{error}");
        assert!(!dir.join("kit").exists());
    }
    std::fs::write(&reg, original).unwrap();
    let (code, output, error) = openswarm(
        &[
            "native",
            "kit",
            "pack",
            "--input",
            reg.to_str().unwrap(),
            "--source-revision",
            &"c".repeat(40),
            "--out",
            "kit",
        ],
        &dir,
    );
    assert_eq!(code, Some(0), "{error}");
    let packed: serde_json::Value = serde_json::from_str(&output).unwrap();
    let digest = packed["kit_digest"].as_str().unwrap();
    std::fs::write(dir.join("spec.toml"), SPEC.replace("count = 2", "count = 3")).unwrap();
    let (code, _, error) = openswarm(
        &[
            "native",
            "kit",
            "prepare",
            "kit",
            "--digest",
            digest,
            "--spec",
            "spec.toml",
            "--admission",
            "admission.json",
            "--run-id",
            "changed-count",
            "--out",
            "refused",
        ],
        &dir,
    );
    assert_eq!(code, Some(1), "{error}");
    assert!(!dir.join("refused").exists(), "pure admission refusal must not reserve output");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn native_kit_model_forks_validate_the_allowlist_and_one_based_overrides() {
    let dir = scratch("kit-models");
    let real = SPEC
        .replace("model = \"mock\"", "model = \"old\"")
        .replace("mode = \"mock\"", "mode = \"openai\"\nmodels = [\"old\"]");
    std::fs::write(dir.join("real.toml"), &real).unwrap();
    let (code, _, error) = openswarm(
        &[
            "native",
            "kit",
            "fork",
            "real.toml",
            "--out",
            "new.toml",
            "--name",
            "new",
            "--model",
            "new",
        ],
        &dir,
    );
    assert_eq!(code, Some(0), "{error}");
    let fork = openswarm_proto::spec::SwarmSpec::from_toml(
        &std::fs::read_to_string(dir.join("new.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(fork.gateway.models, ["new"]);
    assert_eq!(fork.gateway.mode.as_deref(), Some("openai"));
    let mixed_mock = real
        .replace("mode = \"openai\"", "mode = \"mock\"")
        .replace("[\"old\"]", "[\"old\", \"other\"]");
    std::fs::write(dir.join("mixed-mock.toml"), mixed_mock).unwrap();
    let (code, _, error) = openswarm(
        &[
            "native",
            "kit",
            "fork",
            "mixed-mock.toml",
            "--out",
            "bad-mock.toml",
            "--name",
            "bad-mock",
            "--model",
            "new",
        ],
        &dir,
    );
    assert_eq!(code, Some(1), "{error}");
    assert!(error.contains("gateway.models"), "{error}");
    assert!(!dir.join("bad-mock.toml").exists());
    std::fs::write(dir.join("derived.toml"), real.replace("[\"old\"]", "[]")).unwrap();
    let (code, _, error) = openswarm(
        &[
            "native",
            "kit",
            "fork",
            "derived.toml",
            "--out",
            "derived-fork.toml",
            "--name",
            "derived",
        ],
        &dir,
    );
    assert_eq!(code, Some(0), "{error}");
    let derived = openswarm_proto::spec::SwarmSpec::from_toml(
        &std::fs::read_to_string(dir.join("derived-fork.toml")).unwrap(),
    )
    .unwrap();
    assert_eq!(derived.gateway.models, ["old"]);
    for (n, bad) in [
        real.replace("[\"old\"]", "[\"other\"]"),
        real.replace("mode = \"openai\"", "mode = \"unknown\""),
        real.replace("mode = \"openai\"", "mode = \"upstream\""),
        real.replace(
            "mode = \"openai\"",
            "mode = \"openai\"\nupstream = \"http://remote.example\"",
        ),
    ]
    .iter()
    .enumerate()
    {
        std::fs::write(dir.join("bad.toml"), bad).unwrap();
        let out = format!("bad-{n}.toml");
        let (code, _, error) =
            openswarm(&["native", "kit", "fork", "bad.toml", "--out", &out, "--name", "bad"], &dir);
        assert_eq!(code, Some(1), "{error}");
        assert!(!dir.join(out).exists());
    }
    let valid = SPEC.replace(
        "[gateway]",
        "[[agents.overrides]]\nfrom = 2\nto = 2\npolicy = \"greedy\"\n[gateway]",
    );
    std::fs::write(dir.join("overrides.toml"), &valid).unwrap();
    let args = ["native", "kit", "fork", "overrides.toml", "--out", "last.toml", "--name", "last"];
    let (code, _, error) = openswarm(&args, &dir);
    assert_eq!(code, Some(0), "{error}");
    std::fs::remove_file(dir.join("last.toml")).unwrap();
    std::fs::write(dir.join("overrides.toml"), valid.replace("from = 2", "from = 0")).unwrap();
    let (code, _, error) = openswarm(&args, &dir);
    assert_eq!(code, Some(1), "{error}");
    assert!(!dir.join("last.toml").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The real native client journey: a root-registered deployment (`src/native/bootstrap.sh`) whose
/// services are up, driven by this binary as the registered controller UID. Evidence lands under
/// `--evidence`. Until the helper and Witness clients are wired, the journey ends at the
/// `describe` phase with "helper not registered" and that is what this test currently expects.
#[test]
#[ignore = "needs the Linux fixture: root registration, the registered controller uid and OPENSWARM_NATIVE_DEPLOYMENT"]
fn native_client_journey_against_a_registered_deployment() {
    let Some(deployment) = std::env::var_os("OPENSWARM_NATIVE_DEPLOYMENT") else {
        eprintln!("skipped: OPENSWARM_NATIVE_DEPLOYMENT is unset (the root registration fixture is not here)");
        panic!(
            "prerequisite missing: the native journey was asked for but cannot run on this host"
        );
    };
    if !cfg!(target_os = "linux") {
        eprintln!("skipped: the native journey needs Linux (this is {})", std::env::consts::OS);
        panic!("prerequisite missing: not Linux");
    }
    let deployment = PathBuf::from(deployment);
    let spec = deployment.with_file_name("spec.toml");
    let evidence = std::env::var_os("OPENSWARM_NATIVE_EVIDENCE")
        .map_or_else(|| PathBuf::from(".runs/rust-migration/native"), PathBuf::from);
    let (code, _, err) = openswarm(
        &[
            "run",
            "--deployment",
            deployment.to_str().unwrap(),
            "--evidence",
            evidence.to_str().unwrap(),
            spec.to_str().unwrap(),
        ],
        Path::new("."),
    );
    eprintln!("{err}");
    let files = walk(&evidence);
    let latest =
        files.iter().filter(|f| f.ends_with("controller.json")).max().expect("controller evidence");
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(latest).unwrap()).unwrap();
    assert_ne!(v["outcome"], "refused", "{v}");
    assert_eq!(
        v["attached"].as_array().map(Vec::len),
        Some(6),
        "every endpoint of the matrix attached: {v}"
    );
    assert!(v["attached"].as_array().unwrap().iter().all(|a| a["profile"] == "NativeLinux"), "{v}");
    // the seams: once root wires them this becomes `completed` with the Witness verdict
    assert_eq!(v["drive"]["phase"], "describe", "{v}");
    assert_eq!(code, Some(1));
}

#[test]
fn native_kit_checks_resolved_limits_before_output_and_projects_gateway_settings() {
    let dir = scratch("resolved-limits");
    let reg = kit_registration(&dir);
    let (code, output, error) = openswarm(
        &[
            "native",
            "kit",
            "pack",
            "--input",
            reg.to_str().unwrap(),
            "--source-revision",
            &"d".repeat(40),
            "--out",
            "kit",
        ],
        &dir,
    );
    assert_eq!(code, Some(0), "{error}");
    let packed: serde_json::Value = serde_json::from_str(&output).unwrap();
    let digest = packed["kit_digest"].as_str().unwrap();
    let prepare = |out: &str| {
        openswarm(
            &[
                "native",
                "kit",
                "prepare",
                "kit",
                "--digest",
                digest,
                "--spec",
                "spec.toml",
                "--admission",
                "admission.json",
                "--run-id",
                "resolved-2",
                "--out",
                out,
            ],
            &dir,
        )
    };
    for (text, diagnostic) in [
        // the helper starts at most 8 at once (the profile's concurrent_starts is 8 too): 9 is
        // refused
        (SPEC.replace("start_parallel = 2", "start_parallel = 9"), "start_parallel must be 1..=8"),
        // the profile permits 1000 VMs: 999 agents and two world guests do not fit
        (SPEC.replace("count = 2", "count = 999"), "needs 1001 VMs"),
        (SPEC.replace("count = 2", "count = 2\nepisodes = 1000"), "agents.episodes=1000"),
        (format!("{SPEC}\n[limits]\npids = 65\n"), "limits.pids"),
        (
            SPEC.replace("kind = \"firecracker\"", "kind = \"firecracker\"\nimage = \"ignored\""),
            "sandbox.image",
        ),
        (
            SPEC.replace("name = \"market\"", "name = \"market\"\nparams = { unknown = 1 }"),
            "world.params.unknown",
        ),
        (
            SPEC.replace(
                "client = \"nanocodex\"",
                &format!(
                    "client = \"command\"\ncommand_row = \"codex\"\ncommand = [\"{}\"]",
                    ";".repeat(700)
                ),
            ),
            "kernel command line",
        ),
    ] {
        std::fs::write(dir.join("spec.toml"), text).unwrap();
        let (code, _, error) = prepare("refused");
        assert_eq!(code, Some(1), "{error}");
        assert!(error.contains(diagnostic), "wanted {diagnostic}: {error}");
        assert!(!dir.join("refused").exists(), "invalid experiment must not create output");
        let (code, output, error) = openswarm(
            &[
                "native",
                "kit",
                "plan",
                "--kit-manifest",
                "kit/kit.json",
                "--digest",
                digest,
                "--spec",
                "spec.toml",
                "--probe",
                "absent-probe.json",
                "--policy",
                "absent-policy.json",
                "--artifacts",
                "absent-artifacts.json",
            ],
            &dir,
        );
        assert_eq!(code, Some(1), "{error}");
        assert!(output.is_empty(), "refusal must not emit an admission plan");
        assert!(
            error.contains(diagnostic),
            "kit/spec validation must precede probe access: {error}"
        );
        let (code, output, error) = openswarm(
            &[
                "plan",
                "spec.toml",
                "--json",
                "--profile",
                "native",
                "--kit-manifest",
                "kit/kit.json",
                "--kit-digest",
                digest,
            ],
            &dir,
        );
        assert_eq!(code, Some(1), "{error}");
        assert!(output.is_empty());
        assert!(error.contains(diagnostic), "local plan must refuse before host setup: {error}");
    }
    let text = SPEC.replace(
        "mode = \"mock\"",
        "mode = \"mock\"\nmax_output_tokens = 777\nrecord_bodies = true",
    );
    std::fs::write(dir.join("spec.toml"), text).unwrap();
    let (code, _, error) = prepare("prepared");
    assert_eq!(code, Some(0), "{error}");
    let (code, _, error) = openswarm(
        &["native", "plan", "--input", "prepared/registration.toml", "--out", "rendered"],
        &dir,
    );
    assert_eq!(code, Some(0), "{error}");
    let read = |name: &str| -> serde_json::Value {
        serde_json::from_slice(
            &std::fs::read(dir.join("rendered/etc/openswarm/deployments/resolved-2").join(name))
                .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(read("gateway.json")["agent"]["max_output_tokens"], 777);
    assert_eq!(read("gateway.json")["record_bodies"], true);
    assert_eq!(read("gateway.json")["models"], serde_json::json!(["mock"]));
    assert_eq!(read("deployment.json")["start_parallel"], 2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// WORLD_DRIVES.md: a kit carries no world; one kit prepares any world from a per-run drive
/// that `openswarm world drive` builds deterministically; the typed manifest comes from the drive;
/// a swapped drive is refused at registration; a kit built for one world is refused.
#[test]
fn native_one_kit_prepares_any_world_from_a_per_run_drive() {
    let dir = scratch("world-drives");
    let reg = kit_registration(&dir);
    let world = |name: &str, class: &str, params: serde_json::Value| {
        let w = dir.join(name);
        std::fs::create_dir_all(&w).unwrap();
        let manifest = serde_json::json!({"name": name, "api": 2,
            "entry": format!("task:{class}"), "params": params});
        std::fs::write(w.join("manifest.json"), manifest.to_string()).unwrap();
        // never imported on the host: running it would fail the test
        std::fs::write(w.join("task.py"), "raise RuntimeError('must never execute on host')\n")
            .unwrap();
        manifest
    };
    let probe = world(
        "probe",
        "Probe",
        serde_json::json!({"size":{"type":"int", "min":1, "max":3, "default":2}}),
    );
    world("other", "Other", serde_json::json!({}));
    let drive = |src: &str, out: &str| -> serde_json::Value {
        let (code, output, error) = openswarm(&["world", "drive", src, "--out", out], &dir);
        assert_eq!(code, Some(0), "{error}");
        serde_json::from_str(&output).unwrap()
    };
    let p1 = drive("probe", "probe.drive");
    let p2 = drive("probe", "probe-again.drive");
    assert_eq!(p1["drive_sha256"], p2["drive_sha256"], "the same sources, the same drive");
    assert_eq!(
        std::fs::read(dir.join("probe.drive")).unwrap(),
        std::fs::read(dir.join("probe-again.drive")).unwrap()
    );
    let o = drive("other", "other.drive");
    assert_ne!(o["drive_sha256"], p1["drive_sha256"]);
    let (code, _, _) = openswarm(&["world", "drive", "probe", "--out", "probe.drive"], &dir);
    assert_eq!(code, Some(1), "an existing drive is never overwritten");

    let pack = || {
        openswarm(
            &[
                "native",
                "kit",
                "pack",
                "--input",
                "registration.toml",
                "--source-revision",
                "dddddddddddddddddddddddddddddddddddddddd",
                "--out",
                "kit",
            ],
            &dir,
        )
    };
    // a kit with a world artifact is refused: kits carry no world
    let plain = std::fs::read_to_string(&reg).unwrap();
    let mut input: toml::Value = toml::from_str(&plain).unwrap();
    input["artifacts"].as_table_mut().unwrap().insert(
        "world-bundle".into(),
        dir.join("probe.drive").to_string_lossy().into_owned().into(),
    );
    std::fs::write(&reg, toml::to_string(&input).unwrap()).unwrap();
    let (code, _, error) = pack();
    assert_eq!(code, Some(1), "{error}");
    assert!(error.contains("kits carry no world"), "{error}");
    std::fs::write(&reg, plain).unwrap();
    let (code, output, error) = pack();
    assert_eq!(code, Some(0), "{error}");
    let receipt: serde_json::Value = serde_json::from_str(&output).unwrap();
    let digest = receipt["kit_digest"].as_str().unwrap().to_string();
    let stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("kit/kit.json")).unwrap()).unwrap();
    assert!(stored.get("world_manifest").is_none());

    let prepare = |spec: &str, out: &str, drive: Option<&str>| {
        std::fs::write(dir.join(format!("{out}.toml")), spec).unwrap();
        let spec_file = format!("{out}.toml");
        let mut args = vec![
            "native",
            "kit",
            "prepare",
            "kit",
            "--digest",
            &digest,
            "--spec",
            &spec_file,
            "--admission",
            "admission.json",
            "--run-id",
            "typed-2",
            "--out",
            out,
        ];
        if let Some(d) = drive {
            args.extend(["--world-drive", d]);
        }
        openswarm(&args, &dir)
    };
    let custom = |class: &str, params: &str| {
        SPEC.replace("name = \"market\"", &format!("name = \"absent/task.py:{class}\"{params}"))
    };
    // the drive's manifest bounds the knobs; nothing is written on a refusal
    let (code, _, error) =
        prepare(&custom("Probe", "\nparams = { size = 4 }"), "bad", Some("probe.drive"));
    assert_eq!(code, Some(1), "{error}");
    assert!(error.contains("world.params.size"), "{error}");
    assert!(!dir.join("bad").exists());
    // three worlds, one kit, no rebuild
    let (code, out, error) =
        prepare(&custom("Probe", "\nparams = { size = 3 }"), "probe-run", Some("probe.drive"));
    assert_eq!(code, Some(0), "{error}");
    let receipt: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(receipt["world"]["drive_sha256"], p1["drive_sha256"]);
    assert_eq!(receipt["world"]["bundle_sha256"], p1["bundle_sha256"]);
    assert_eq!(receipt["kit_digest"], digest.as_str());
    assert_eq!(
        std::fs::read(dir.join("probe-run/world.drive")).unwrap(),
        std::fs::read(dir.join("probe.drive")).unwrap()
    );
    let (code, _, error) = prepare(&custom("Other", ""), "other-run", Some("other.drive"));
    assert_eq!(code, Some(0), "{error}");
    let (code, _, error) = prepare(SPEC, "market-run", None);
    assert_eq!(code, Some(0), "{error}");
    // a drive for a built-in, no drive for a custom world, another world's drive for a class
    let (code, _, error) = prepare(SPEC, "market-drive", Some("probe.drive"));
    assert!(code == Some(1) && error.contains("built in"), "{error}");
    let (code, _, error) = prepare(&custom("Probe", ""), "no-drive", None);
    assert!(code == Some(1) && error.contains("--world-drive"), "{error}");
    let (code, _, error) = prepare(&custom("Probe", ""), "wrong-world", Some("other.drive"));
    assert!(code == Some(1) && error.contains("not the bundle's entry"), "{error}");

    // registration renders the registry copy, the descriptor's pin and the drive's manifest
    let (code, _, error) = openswarm(
        &["native", "plan", "--input", "probe-run/registration.toml", "--out", "rendered"],
        &dir,
    );
    assert_eq!(code, Some(0), "{error}");
    let registry = dir.join("rendered/etc/openswarm/deployments/typed-2");
    let descriptor: serde_json::Value =
        serde_json::from_slice(&std::fs::read(registry.join("deployment.json")).unwrap()).unwrap();
    assert_eq!(descriptor["world_manifest"], probe);
    assert_eq!(
        descriptor["artifacts"]["world-drive"]["sha256"],
        format!("sha256:{}", p1["drive_sha256"].as_str().unwrap())
    );
    assert_eq!(
        std::fs::read(registry.join("world/world.drive")).unwrap(),
        std::fs::read(dir.join("probe.drive")).unwrap()
    );
    // a swapped drive at the prepared path is refused at registration
    let prepared = dir.join("probe-run/world.drive");
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(&prepared, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::copy(dir.join("other.drive"), &prepared).unwrap();
    let (code, _, error) = openswarm(
        &["native", "plan", "--input", "probe-run/registration.toml", "--out", "swapped"],
        &dir,
    );
    assert_eq!(code, Some(1), "{error}");
    assert!(error.contains("is not the prepared"), "{error}");
    assert!(!dir.join("swapped").exists());

    // a kit built for one world, before per-run drives, is refused with the reason
    let original = std::fs::read_to_string(dir.join("kit/kit.json")).unwrap();
    let cut = original.rfind("\n}").unwrap();
    let raw = format!("{},\n  \"world_manifest\": {}\n}}", &original[..cut], probe).into_bytes();
    use sha2::{Digest as _, Sha256};
    let pin = format!("{:x}", Sha256::digest(&raw));
    std::fs::write(dir.join("kit/kit.json"), raw).unwrap();
    let (code, _, error) = openswarm(&["native", "kit", "verify", "kit", "--digest", &pin], &dir);
    assert_eq!(code, Some(1), "{error}");
    assert!(error.contains("kits carry no world"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}
