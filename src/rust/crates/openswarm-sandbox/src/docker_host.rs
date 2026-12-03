//! Admission for the official Docker prototype profile. Inspect configuration before launch;
//! the guest probes then verify the effective limits and socket transport on the real host.

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::{path::Path, time::Duration};

use crate::{cli, docker::DockerCli};

/// Tested patched Desktop floor, including the 4.93 VM-to-host socket-forward security fix.
const MIN_DESKTOP: (u32, u32, u32) = (4, 95, 0);

pub(crate) async fn admit(cli: &DockerCli, executable: &Path) -> Result<String> {
    let info = cli.args(&["info", "--format", "{{json .}}"], Duration::from_secs(30)).await?;
    if !info.ok {
        bail!("docker info: {}", info.why());
    }
    let info: Value = serde_json::from_str(info.stdout.trim()).context("docker info: not JSON")?;
    let desktop = if cfg!(target_os = "macos") {
        // Resolve the installation that owns the pinned executable, not a second Desktop app.
        let app =
            executable.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).context(
                "macOS prototyping needs the Docker Desktop CLI installed inside Docker.app",
            )?;
        let plist = app.join("Contents/Info.plist");
        let output = cli::run_args(
            "/usr/libexec/PlistBuddy",
            &[
                "-c",
                "Print:CFBundleShortVersionString",
                plist.to_str().context("Docker app path is not UTF-8")?,
            ],
            Duration::from_secs(5),
        )
        .await?;
        if !output.ok {
            bail!("cannot read Docker Desktop version: {}", output.why());
        }
        Some(
            cli::version_in(&output.stdout)
                .context("Docker Desktop version is not major.minor.patch")?,
        )
    } else {
        None
    };
    policy(&info, std::env::consts::OS, desktop)
}

fn policy(info: &Value, os: &str, desktop: Option<(u32, u32, u32)>) -> Result<String> {
    if info["OSType"] != "linux" {
        bail!("Docker prototyping requires Linux containers");
    }
    if info["CgroupVersion"] != "2" {
        bail!("Docker prototyping requires cgroup v2; resource limits must be enforced");
    }
    let options =
        info["SecurityOptions"].as_array().context("docker info has no security options")?;
    let enabled = |name: &str| {
        options
            .iter()
            .filter_map(Value::as_str)
            .any(|s| s.split(',').any(|p| p == format!("name={name}")))
    };
    if !enabled("seccomp") {
        bail!("Docker's default seccomp profile must be enabled");
    }
    match os {
        "linux" => {
            if info["CgroupDriver"] != "systemd" {
                bail!("rootless Docker prototyping requires the systemd cgroup driver");
            }
            if !enabled("rootless") {
                bail!("Linux Docker prototyping requires rootless Docker Engine; select your rootless context (docs/DOCKER_PROTOTYPE.md)");
            }
            Ok("PROTOTYPING USE ONLY: rootless Engine, shared host kernel; effective limits checked in each guest".into())
        }
        "macos" => {
            if info["OperatingSystem"].as_str().is_none_or(|s| !s.contains("Docker Desktop")) {
                bail!("macOS Docker prototyping requires local Docker Desktop with VirtioFS");
            }
            let v = desktop.context("Docker Desktop version is required")?;
            if v < MIN_DESKTOP {
                bail!("Docker Desktop {}.{}.{} is too old: need patched Docker Desktop 4.95.0 or newer with VirtioFS", v.0,v.1,v.2);
            }
            Ok(format!("PROTOTYPING USE ONLY: Desktop {}.{}.{}, shared Linux VM kernel; enable VirtioFS, each run verifies transport",v.0,v.1,v.2))
        }
        _ => bail!("Docker prototyping supports macOS and Linux only"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn info() -> Value {
        json!({"OSType":"linux","CgroupVersion":"2","CgroupDriver":"systemd",
            "SecurityOptions":["name=seccomp,profile=builtin","name=rootless"],
            "OperatingSystem":"Docker Desktop"})
    }

    #[test]
    fn rootless_limits_and_seccomp_are_required() {
        assert!(policy(&info(), "linux", None).is_ok());
        for (key, value) in [
            ("CgroupVersion", json!("1")),
            ("CgroupDriver", json!("none")),
            ("SecurityOptions", json!(["name=rootless"])),
            ("SecurityOptions", json!(["name=seccomp,profile=builtin"])),
        ] {
            let mut v = info();
            v[key] = value;
            assert!(policy(&v, "linux", None).is_err(), "{v}");
        }
    }

    #[test]
    fn mac_requires_patched_desktop_with_socket_sharing() {
        let mut v = info();
        v["SecurityOptions"] = json!(["name=seccomp,profile=builtin"]);
        assert!(policy(&v, "macos", Some((4, 95, 0))).is_ok());
        assert!(policy(&v, "macos", Some((4, 48, 0))).unwrap_err().to_string().contains("too old"));
        assert!(policy(&v, "macos", None).is_err());
        v["OperatingSystem"] = json!("remote Linux");
        assert!(policy(&v, "macos", Some((4, 95, 0))).is_err());
    }
}
