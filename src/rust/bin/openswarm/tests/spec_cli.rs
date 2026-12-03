//! Validate and preview the intended experiment through the public CLI, before any provider,
//! world process, run directory or ownership claim is created. These are offline contracts;
//! they make no sandbox or native-host acceptance claim.

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::{json, Value};

const BASE: &str = r#"
name = "spec-acceptance"
[world]
name = "commons"
[agents]
count = 3
client = "scripted"
[sandbox]
kind = "process"
reason = "trusted offline CLI acceptance"
"#;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "osw-spec-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let bins = root.join("sentinel-bin");
        fs::create_dir(&bins).unwrap();
        // An accidental subprocess is observable without contacting a real runtime or
        // importing a world. The CLI itself is always invoked by its absolute build path.
        for name in ["uv", "python3", "docker", "container", "swarm", "openswarm-world"] {
            let path = bins.join(name);
            fs::write(
                &path,
                "#!/bin/sh\nprintf '%s\\n' \"$0\" >> \"$OPENSWARM_TEST_STARTED\"\nexit 97\n",
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Fixture { root }
    }

    fn spec(&self, value: &toml::Value) -> PathBuf {
        let path = self.root.join("spec.toml");
        fs::write(&path, toml::to_string(value).unwrap()).unwrap();
        path
    }

    fn invoke(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_openswarm"))
            .args(args)
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", self.root.join("sentinel-bin"))
            .env("HOME", &self.root)
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("OPENSWARM_TEST_STARTED", self.root.join("started"))
            .env("OPENSWARM_SWARM_BIN", self.root.join("sentinel-bin/swarm"))
            .env("OPENSWARM_DEV_ROOT", Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .unwrap()
    }

    fn untouched(&self) {
        for name in ["runs", "state", "started", "imported"] {
            assert!(!self.root.join(name).exists(), "unexpected side effect: {name}");
        }
    }

    fn plan(&self, spec: &toml::Value, profile: &str) -> Value {
        self.spec(spec);
        let out = self.invoke(&["plan", "spec.toml", "--json", "--profile", profile]);
        assert!(out.status.success(), "{}", diagnostic(&out));
        self.untouched();
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn diagnostic(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

fn base() -> toml::Value {
    toml::from_str(BASE).unwrap()
}

fn set(spec: &mut toml::Value, path: &str, value: toml::Value) {
    let mut parts = path.split('.').peekable();
    let mut node = spec;
    while let Some(part) = parts.next() {
        let table = node.as_table_mut().unwrap();
        if parts.peek().is_none() {
            table.insert(part.into(), value);
            return;
        }
        node = table.entry(part).or_insert_with(|| toml::Value::Table(Default::default()));
    }
    panic!("empty field path");
}

fn refused_everywhere(spec: toml::Value, field: &str, suggestion: Option<&str>) {
    let fixture = Fixture::new();
    fixture.spec(&spec);
    for args in [
        vec!["check", "spec.toml"],
        vec!["doctor", "spec.toml", "--json"],
        vec!["plan", "spec.toml", "--json"],
        vec!["run", "spec.toml", "--plan", "--runs", "runs"],
        vec!["run", "spec.toml", "--runs", "runs"],
    ] {
        let out = fixture.invoke(&args);
        let error = diagnostic(&out);
        assert!(!out.status.success(), "{args:?} accepted {field}: {error}");
        assert!(error.contains(field), "{args:?} lost field {field}: {error}");
        if let Some(word) = suggestion {
            assert!(error.contains(word), "{args:?} omitted suggestion {word}: {error}");
        }
        fixture.untouched();
    }
}

#[test]
fn invalid_scalar_fields_fail_before_run_or_provider_side_effects() {
    let cases: Vec<(&str, toml::Value)> = vec![
        ("name", "invalid name".into()),
        ("name", "../outside".into()),
        ("name", "".into()),
        ("world.duration_s", (-1.0).into()),
        ("world.duration_s", 0.0.into()),
        ("world.duration_s", f64::NAN.into()),
        ("world.duration_s", f64::INFINITY.into()),
        ("world.standings_every_s", (-1.0).into()),
        ("world.standings_every_s", f64::INFINITY.into()),
        ("agents.count", 0.into()),
        ("agents.count", 1001.into()),
        ("agents.client", "not-a-client".into()),
        ("agents.policy", "contains spaces".into()),
        ("agents.policy", "x".repeat(33).into()),
        ("agents.model", "contains spaces".into()),
        ("agents.model", "x".repeat(129).into()),
        ("agents.episodes", 0.into()),
        ("agents.episode_timeout_s", 0.into()),
        ("sandbox.cpus", 0.into()),
        ("sandbox.memory_mib", 0.into()),
        ("sandbox.start_parallel", 0.into()),
        ("sandbox.reason", "".into()),
        ("gateway.mode", "not-a-mode".into()),
        ("limits.edge_rps", (-1.0).into()),
        ("limits.edge_rps", f64::INFINITY.into()),
    ];
    for (field, value) in cases {
        let mut spec = base();
        set(&mut spec, field, value);
        refused_everywhere(spec, field, None);
    }
}

#[test]
fn malformed_teams_and_agent_overrides_have_the_same_offline_refusal() {
    for teams in [
        toml::Value::String("2x2".into()),
        toml::Value::String("0x3".into()),
        toml::Value::String("not-teams".into()),
        toml::Value::try_from(BTreeMap::from([("red", vec!["agent-1", "agent-2"])])).unwrap(),
        toml::Value::try_from(BTreeMap::from([
            ("red", vec!["agent-1", "agent-2"]),
            ("blue", vec!["agent-2", "agent-3"]),
        ]))
        .unwrap(),
        toml::Value::try_from(BTreeMap::from([("red", vec!["agent-1", "agent-2", "agent-4"])]))
            .unwrap(),
    ] {
        let mut spec = base();
        set(&mut spec, "world.teams", teams);
        refused_everywhere(spec, "world.teams", None);
    }
    for (extra, field) in [
        ("[[agents.overrides]]\nfrom = 0\nto = 1\n", "agents.overrides"),
        ("[[agents.overrides]]\nfrom = 2\nto = 4\n", "agents.overrides"),
        ("[[agents.overrides]]\nfrom = 1\nto = 1\nclient = \"bogus\"\n", "client"),
        (
            "[[agents.overrides]]\nfrom = 1\nto = 1\npolicy = \"not plain\"\n",
            "agents.overrides.policy",
        ),
        (
            "[[agents.overrides]]\nfrom = 1\nto = 1\nmodel = \"not plain\"\n",
            "agents.overrides.model",
        ),
    ] {
        let spec = toml::from_str(&format!("{BASE}{extra}")).unwrap();
        refused_everywhere(spec, field, None);
    }
    let mut command = base();
    set(&mut command, "agents.client", "command".into());
    refused_everywhere(command, "agents.command", None);
}

#[test]
fn command_settings_are_bounded_before_expansion_or_guest_launch() {
    let mut spec = base();
    set(&mut spec, "agents.client", "command".into());
    set(&mut spec, "gateway.mode", "mock".into());
    set(
        &mut spec,
        "agents.command",
        toml::Value::try_from(vec!["echo".to_string(), "x".repeat(8192), "x".repeat(8192)])
            .unwrap(),
    );
    refused_everywhere(spec.clone(), "agents.command", Some("16 KiB"));
    // JSON escaping, not just argv lengths, determines the actual setting size.
    set(
        &mut spec,
        "agents.command",
        toml::Value::try_from(vec!["echo".to_string(), "\n".repeat(8192)]).unwrap(),
    );
    refused_everywhere(spec.clone(), "agents.command", Some("16 KiB"));
    set(&mut spec, "agents.command", toml::Value::try_from(vec!["echo"]).unwrap());
    set(&mut spec, "sandbox.kind", "firecracker".into());
    set(&mut spec, "agents.command_row", "not plain".into());
    refused_everywhere(spec, "agents.command_row", None);
}

#[test]
fn the_aggregate_plan_bound_counts_escaped_command_settings() {
    let mut spec = base();
    set(&mut spec, "agents.client", "command".into());
    set(&mut spec, "agents.count", 1000.into());
    set(&mut spec, "gateway.mode", "mock".into());
    set(
        &mut spec,
        "agents.command",
        toml::Value::try_from(vec!["echo".to_string(), "\u{1}".repeat(1000)]).unwrap(),
    );
    refused_everywhere(spec, "resolved plan", Some("4 MiB"));
}

#[test]
fn docker_export_capacity_is_checked_before_any_container_or_service() {
    let mut spec = base();
    set(&mut spec, "sandbox.kind", "docker".into());
    set(&mut spec, "agents.episodes", 16.into());
    refused_everywhere(spec, "agents.episodes", Some("15"));
}

#[test]
fn profile_resource_bounds_fail_before_allocation() {
    for (kind, field, value) in [
        ("firecracker", "sandbox.cpus", 33),
        ("firecracker", "sandbox.memory_mib", 127),
        ("firecracker", "sandbox.memory_mib", 8193),
        ("docker", "sandbox.cpus", 65),
        ("apple", "sandbox.cpus", 65),
    ] {
        let mut spec = base();
        set(&mut spec, "sandbox.kind", kind.into());
        set(&mut spec, field, value.into());
        refused_everywhere(spec, field, None);
    }
}

#[test]
fn provider_defaults_in_plans_match_the_gateway_owner() {
    for (mode, upstream) in
        [("openai", "https://api.openai.com"), ("anthropic", "https://api.anthropic.com")]
    {
        for profile in ["development", "native"] {
            let fixture = Fixture::new();
            let mut spec = base();
            set(&mut spec, "agents.model", "model".into());
            set(&mut spec, "gateway.mode", mode.into());
            if profile == "native" {
                set(&mut spec, "sandbox.kind", "firecracker".into());
            }
            let plan = fixture.plan(&spec, profile);
            assert_eq!(plan["spec"]["gateway"]["upstream"], upstream);
            assert_eq!(plan["spec"]["gateway"]["max_output_tokens"], 4096);
        }
    }
}

#[test]
fn unknown_wrongly_typed_and_out_of_range_world_parameters_cannot_launch() {
    for (key, value, suggestion) in [
        ("endowmnt", 1.into(), Some("endowment")),
        ("endowment", true.into(), None),
        ("endowment", "ten".into(), None),
        ("endowment", (-1).into(), None),
        ("roundS", 0.into(), None),
    ] {
        let mut spec = base();
        set(&mut spec, &format!("world.params.{key}"), value);
        refused_everywhere(spec, &format!("world.params.{key}"), suggestion);
    }
}

#[test]
fn unsupported_profile_settings_and_invalid_gateway_urls_are_refused_offline() {
    for field in ["limits.max_body_bytes", "limits.tool_output_bytes"] {
        let mut spec = base();
        set(&mut spec, field, 1024.into());
        refused_everywhere(spec, field, None);
    }
    for kind in ["process", "firecracker"] {
        let mut spec = base();
        set(&mut spec, "sandbox.kind", kind.into());
        set(&mut spec, "sandbox.image", "an-image-that-is-never-pulled".into());
        refused_everywhere(spec, "sandbox.image", None);
    }
    let mut native_key = base();
    set(&mut native_key, "sandbox.kind", "firecracker".into());
    set(&mut native_key, "gateway.mode", "openai".into());
    set(&mut native_key, "gateway.models", toml::Value::try_from(vec!["mock"]).unwrap());
    set(&mut native_key, "gateway.key_file", "/does-not-exist/provider.key".into());
    refused_everywhere(native_key, "gateway.key_file", None);

    for url in ["not-a-url", "http://example.invalid", "https://user:password@example.invalid"] {
        let mut spec = base();
        set(&mut spec, "gateway.mode", "upstream".into());
        set(&mut spec, "gateway.models", toml::Value::try_from(vec!["mock"]).unwrap());
        set(&mut spec, "gateway.upstream", url.into());
        refused_everywhere(spec, "gateway.upstream", None);
    }
}

#[test]
fn offline_plan_exposes_defaults_overrides_and_the_native_world_cohort() {
    let fixture = Fixture::new();
    let mut spec = base();
    let plan = fixture.plan(&spec, "development");
    assert_eq!(plan["schema"], "openswarm.resolved-plan/1");
    assert_eq!(plan["profile"], "development");
    assert_eq!(plan["spec"]["world"]["duration_s"], 300.0);
    assert_eq!(plan["spec"]["agents"]["episodes"], 12);
    assert_eq!(plan["spec"]["agents"]["episode_timeout_s"], 86400);
    assert_eq!(plan["spec"]["sandbox"]["cpus"], 1);
    assert_eq!(plan["spec"]["sandbox"]["memory_mib"], 1024);
    assert_eq!(plan["spec"]["sandbox"]["start_parallel"], 8);
    assert_eq!(plan["effective_params"]["endowment"], 10);
    assert_eq!(plan["effective_params"]["factor"], 1.6);
    assert_eq!(plan["effective_params"]["roundS"], 15);
    assert_eq!(plan["agents"].as_array().unwrap().len(), 3);

    set(&mut spec, "agents.client", "nanocodex".into());
    set(&mut spec, "agents.model", "mock-a".into());
    set(&mut spec, "gateway.mode", "mock".into());
    set(&mut spec, "gateway.models", toml::Value::try_from(vec!["mock-a", "mock-b"]).unwrap());
    set(&mut spec, "gateway.max_output_tokens", 321.into());
    set(&mut spec, "world.params.endowment", 17.into());
    set(
        &mut spec,
        "agents.overrides",
        toml::Value::try_from(vec![json!({"from": 2, "to": 2, "model": "mock-b"})]).unwrap(),
    );
    let plan = fixture.plan(&spec, "development");
    assert_eq!(plan["effective_params"]["endowment"], 17);
    assert_eq!(plan["spec"]["gateway"]["max_output_tokens"], 321);
    assert_eq!(plan["agents"][0]["settings"]["model"], "mock-a");
    assert_eq!(plan["agents"][1]["settings"]["model"], "mock-b");
    assert_eq!(plan["agents"][2]["settings"]["model"], "mock-a");
    let run_preview = fixture.invoke(&["run", "spec.toml", "--plan", "--runs", "runs"]);
    assert!(run_preview.status.success(), "{}", diagnostic(&run_preview));
    assert_eq!(serde_json::from_slice::<Value>(&run_preview.stdout).unwrap(), plan);
    fixture.untouched();

    set(&mut spec, "sandbox.kind", "firecracker".into());
    let native = fixture.plan(&spec, "native");
    assert_eq!(native["profile"], "native");
    assert_eq!(native["required_vms"], 5);
    assert_eq!(native["spec"]["gateway"]["max_output_tokens"], 321);
}

#[test]
fn custom_schema_validation_never_imports_the_world_on_the_host() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.join("task.py"),
        "from pathlib import Path\nPath(__file__).with_name('imported').write_text('UNSAFE IMPORT')\nraise RuntimeError('must not import on host')\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("manifest.json"),
        json!({
            "name": "explosive", "entry": "task:Explosive", "api": 2,
            "params": {"count": {"type": "int", "default": 2, "min": 1, "max": 5, "doc": "number of items"}},
        })
        .to_string(),
    )
    .unwrap();
    let mut spec = base();
    set(&mut spec, "world.name", "task.py:Explosive".into());
    set(&mut spec, "sandbox.kind", "firecracker".into());
    let plan = fixture.plan(&spec, "native");
    assert_eq!(plan["effective_params"]["count"], 2);
    let checked = fixture.invoke(&["check", "spec.toml"]);
    assert!(checked.status.success(), "{}", diagnostic(&checked));
    fixture.untouched();

    set(&mut spec, "world.params.count", 6.into());
    fixture.spec(&spec);
    for args in [
        vec!["check", "spec.toml"],
        vec!["doctor", "spec.toml", "--json"],
        vec!["plan", "spec.toml", "--json", "--profile", "native"],
        vec!["run", "spec.toml", "--runs", "runs"],
    ] {
        let out = fixture.invoke(&args);
        assert!(!out.status.success(), "{args:?} accepted invalid custom params");
        assert!(diagnostic(&out).contains("world.params.count"), "{}", diagnostic(&out));
        fixture.untouched();
    }

    set(&mut spec, "world.params.count", 2.into());
    fixture.spec(&spec);
    let manifest_path = fixture.root.join("manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();
    manifest["entry"] = json!("task:DifferentWorld");
    fs::write(&manifest_path, manifest.to_string()).unwrap();
    let out = fixture.invoke(&["plan", "spec.toml", "--json", "--profile", "native"]);
    assert!(!out.status.success(), "accepted a different world's declaration");
    assert!(diagnostic(&out).contains("entry"), "{}", diagnostic(&out));
    fixture.untouched();

    fs::remove_file(manifest_path).unwrap();
    let out = fixture.invoke(&["check", "spec.toml"]);
    assert!(!out.status.success(), "custom code without a schema was accepted");
    assert!(diagnostic(&out).contains("manifest"), "{}", diagnostic(&out));
    fixture.untouched();
}

#[test]
fn a_native_image_override_is_refused_before_deployment_or_evidence_access() {
    let fixture = Fixture::new();
    let mut spec = base();
    set(&mut spec, "sandbox.kind", "firecracker".into());
    fixture.spec(&spec);
    let out = fixture.invoke(&[
        "run",
        "spec.toml",
        "--deployment",
        "missing-deployment.json",
        "--image",
        "unsupported",
        "--evidence",
        "evidence",
        "--runs",
        "runs",
    ]);
    assert!(!out.status.success(), "native run ignored --image");
    assert!(diagnostic(&out).contains("sandbox.image"), "{}", diagnostic(&out));
    assert!(!fixture.root.join("evidence").exists());
    fixture.untouched();
}

#[test]
fn doctor_validates_image_overrides_before_any_provider_or_world_probe() {
    let fixture = Fixture::new();
    fixture.spec(&base());
    let out = fixture.invoke(&[
        "doctor",
        "spec.toml",
        "--image",
        "openswarm-guest:unsupported-for-process",
        "--json",
    ]);
    assert!(!out.status.success(), "doctor ignored a process image override");
    assert!(diagnostic(&out).contains("sandbox.image"), "{}", diagnostic(&out));
    fixture.untouched();
}

#[test]
fn world_test_refuses_custom_source_before_spawning_a_host_program() {
    let fixture = Fixture::new();
    fs::write(
        fixture.root.join("task.py"),
        "from pathlib import Path\nPath(__file__).with_name('imported').write_text('UNSAFE IMPORT')\nraise RuntimeError('must not import on host')\n",
    )
    .unwrap();
    fs::write(
        fixture.root.join("manifest.json"),
        json!({"name":"explosive", "entry":"task:Explosive", "api":2, "params":{}}).to_string(),
    )
    .unwrap();
    let out = fixture.invoke(&[
        "world",
        "test",
        "task.py:Explosive",
        "--agents",
        "2",
        "--seconds",
        "0.1",
    ]);
    // A world that is not built in plays only in its locked container, or on the host with
    // --host-dev. Docker answers with a failure here (the sentinel), so play refuses after that
    // one probe: nothing imported the world and no host interpreter or swarm process started.
    assert!(!out.status.success(), "world test accepted a custom host import");
    assert!(diagnostic(&out).contains("--host-dev"), "{}", diagnostic(&out));
    let started = fs::read_to_string(fixture.root.join("started")).unwrap_or_default();
    assert!(
        started.lines().all(|line| line.ends_with("/docker")),
        "a host program other than the docker probe started: {started}"
    );
    for name in ["runs", "state", "imported"] {
        assert!(!fixture.root.join(name).exists(), "unexpected side effect: {name}");
    }
}

#[test]
fn duplicate_manifest_fields_are_refused_without_imports_or_provider_calls() {
    let fixture = Fixture::new();
    let mut spec = base();
    set(&mut spec, "world.name", "task.py:Explosive".into());
    set(&mut spec, "sandbox.kind", "firecracker".into());
    fixture.spec(&spec);
    for declaration in [
        r#"{"name":"explosive","entry":"task:Explosive","api":2,"api":1,"params":{}}"#,
        r#"{"name":"explosive","entry":"task:Explosive","api":2,"params":{"count":{"type":"int","default":2,"default":3}}}"#,
    ] {
        fs::write(fixture.root.join("manifest.json"), declaration).unwrap();
        for args in [
            vec!["check", "spec.toml"],
            vec!["doctor", "spec.toml", "--json"],
            vec!["plan", "spec.toml", "--json"],
            vec!["run", "spec.toml", "--runs", "runs"],
        ] {
            let out = fixture.invoke(&args);
            assert!(!out.status.success(), "{args:?} accepted duplicate manifest fields");
            assert!(diagnostic(&out).contains("duplicate"), "{}", diagnostic(&out));
            fixture.untouched();
        }
    }
}

#[test]
fn an_explicit_manifest_cannot_replace_a_builtin_parameter_contract() {
    let fixture = Fixture::new();
    let mut spec = base();
    set(&mut spec, "world.params.endowmnt", 1.into());
    fixture.spec(&spec);
    fs::write(
        fixture.root.join("override.json"),
        json!({
            "name": "commons", "entry": "task:Commons", "api": 2,
            "params": {"endowmnt": {"type": "int", "default": 1, "min": 1, "max": 5, "doc": "incorrect name"}},
        })
        .to_string(),
    )
    .unwrap();
    for verb in ["check", "plan"] {
        let out = fixture.invoke(&[verb, "spec.toml", "--world-manifest", "override.json"]);
        assert!(!out.status.success(), "{verb} let a sidecar redefine builtin parameters");
        assert!(diagnostic(&out).contains("world"), "{}", diagnostic(&out));
        fixture.untouched();
    }
}
