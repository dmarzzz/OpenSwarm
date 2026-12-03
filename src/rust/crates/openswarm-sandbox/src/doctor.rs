//! Host checks per provider, for `openswarm doctor`: what is installed and at which version,
//! whether the hardware virtualisation a provider needs is there, whether the guest image is
//! present, and the free disk.

use std::{path::Path, time::Duration};

use serde::Serialize;

use crate::{
    apple,
    cli::{self, run_args},
    docker, firecracker,
};

/// Below this much free disk a run is likely to fail (images, per-agent root filesystems, records).
pub const MIN_FREE_GIB: u64 = 15;
const LIMIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub provider: &'static str,
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

fn check(provider: &'static str, name: &'static str, r: Result<String, String>) -> Check {
    match r {
        Ok(detail) => Check { provider, name, ok: true, detail },
        Err(detail) => Check { provider, name, ok: false, detail },
    }
}

/// Every check for one provider. `image`: the guest image to look for; `disk`: where runs are
/// written.
pub async fn doctor(kind: &str, image: Option<&str>, disk: &Path) -> Vec<Check> {
    let mut out = match kind {
        "apple" => apple_checks(image).await,
        "docker" => docker_checks(image).await,
        "firecracker" => firecracker_checks(image).await,
        "process" => vec![check(
            "process",
            "isolation",
            Ok("none: rehearsal only, needs sandbox.reason".into()),
        )],
        k => vec![check("doctor", "provider", Err(format!("unknown provider {k:?}")))],
    };
    let p: &'static str = match kind {
        "apple" => "apple",
        "docker" => "docker",
        "firecracker" => "firecracker",
        _ => "process",
    };
    out.push(check(p, "free-disk", free_disk(disk).await));
    out
}

async fn apple_checks(image: Option<&str>) -> Vec<Check> {
    let mut out = Vec::new();
    let macos = apple::macos_version().await.map_err(|e| e.to_string());
    out.push(check(
        "apple",
        "macos",
        macos.as_ref().map_err(Clone::clone).and_then(|v| {
            if v.0 >= 26 {
                Ok(format!("macOS {}.{}", v.0, v.1))
            } else {
                Err(format!("macOS {}.{}: need 26 or later", v.0, v.1))
            }
        }),
    ));
    out.push(check("apple", "virtualization", sysctl_one("kern.hv_support").await));
    let cli = apple::cli_version().await.map_err(|e| e.to_string()).and_then(|v| {
        if (v.0, v.1) == apple::VERIFIED_CLI {
            Ok(format!("container CLI {}.{}.{}", v.0, v.1, v.2))
        } else {
            Err(format!("container CLI {}.{}.{}: verified with 1.5.x", v.0, v.1, v.2))
        }
    });
    let have_cli = cli.is_ok();
    out.push(check("apple", "container-cli", cli));
    if !have_cli {
        return out;
    }
    let st = run_args("container", &["system", "status"], LIMIT).await.map_err(|e| e.to_string());
    out.push(check(
        "apple",
        "container-service",
        st.and_then(|o| {
            if o.ok {
                Ok("running".into())
            } else {
                Err("not running: run `container system start`".into())
            }
        }),
    ));
    if let Some(i) = image {
        let r = match apple::image_digests(i).await {
            Ok(Some((_, m))) => Ok(format!("{i}: {} manifest {m}", apple::PLATFORM)),
            Ok(None) => Err(format!("{i}: not in container's store (build it: just guest)")),
            Err(e) => Err(e.to_string()),
        };
        out.push(check("apple", "image", r));
    }
    out
}

async fn docker_checks(image: Option<&str>) -> Vec<Check> {
    let mut out = Vec::new();
    let daemon = docker::prototype_host_check().await.map_err(|e| e.to_string());
    let ok = daemon.is_ok();
    out.push(check("docker", "daemon", daemon));
    if ok && let Some(i) = image {
        let r = match docker::image_id(i).await {
            Ok(Some((id, _))) => Ok(format!("{i}: {id}")),
            Ok(None) => Err(format!("{i}: not present (build it: just guest)")),
            Err(e) => Err(e.to_string()),
        };
        out.push(check("docker", "image", r));
    }
    out
}

async fn firecracker_checks(image: Option<&str>) -> Vec<Check> {
    let mut out = Vec::new();
    if !cfg!(target_os = "linux") {
        out.push(check("firecracker", "os", Err("firecracker needs Linux with KVM".into())));
        return out;
    }
    let cfg = firecracker::Config::from_env();
    let root = if crate::sys::euid() == 0 {
        Ok("running as root (the jailer needs it)".into())
    } else {
        Err("not root: the firecracker provider runs as root, as the jailer must".into())
    };
    out.push(check("firecracker", "root", root));
    let kvm = match std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm") {
        Ok(_) => Ok("/dev/kvm: read-write".into()),
        Err(e) => Err(format!("/dev/kvm: {e}")),
    };
    out.push(check("firecracker", "kvm", kvm));
    for (name, bin) in [("firecracker", "firecracker"), ("jailer", "jailer")] {
        let r = match cli::which(bin) {
            None => Err(format!("{bin}: not on PATH (install {}x)", firecracker::VERIFIED)),
            Some(_) => firecracker::version(bin).await.map_err(|e| e.to_string()),
        };
        out.push(check("firecracker", name, r));
    }
    let k = &cfg.kernel;
    let kernel = match std::fs::metadata(k) {
        Ok(m) if m.is_file() => Ok(format!("{} ({} bytes)", k.display(), m.len())),
        Ok(_) => Err(format!("{}: not a file", k.display())),
        Err(e) => Err(format!("{}: {e} (set OPENSWARM_FC_KERNEL)", k.display())),
    };
    out.push(check("firecracker", "kernel", kernel));
    let v2 = if Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
        Ok("/sys/fs/cgroup is cgroup v2".into())
    } else {
        Err("/sys/fs/cgroup is not cgroup v2 (boot with systemd.unified_cgroup_hierarchy=1)".into())
    };
    out.push(check("firecracker", "cgroup-v2", v2));
    if let Some(i) = image {
        let id = if i.starts_with("sha256:") {
            Ok(i.to_string())
        } else {
            match docker::image_id(i).await {
                Ok(Some((id, _))) => Ok(id),
                Ok(None) => Err(format!("{i}: not in docker's store (build it: just guest)")),
                Err(e) => Err(e.to_string()),
            }
        };
        let r = id.and_then(|id| {
            let (drive, sum) =
                firecracker::drive_paths(&cfg.drives, &id).map_err(|e| e.to_string())?;
            if drive.is_file() && sum.is_file() {
                Ok(format!("{i}: drive {}", drive.display()))
            } else {
                Err(format!(
                    "{i}: no drive at {}: sudo scripts/build-rootfs.sh {i}",
                    drive.display()
                ))
            }
        });
        out.push(check("firecracker", "drive", r));
    }
    out
}

/// `sysctl -n <key>` must say 1.
async fn sysctl_one(key: &str) -> Result<String, String> {
    match run_args("sysctl", &["-n", key], LIMIT).await {
        Ok(o) if o.stdout.trim() == "1" => Ok(format!("{key} = 1")),
        Ok(o) => Err(format!("{key} = {:?}", o.stdout.trim())),
        Err(e) => Err(e.to_string()),
    }
}

/// Free space where runs are written (`df -Pk`), at least [`MIN_FREE_GIB`].
async fn free_disk(path: &Path) -> Result<String, String> {
    let p = path.display().to_string();
    let o = run_args("df", &["-Pk", &p], LIMIT).await.map_err(|e| e.to_string())?;
    let kib = parse_df(&o.stdout).ok_or_else(|| format!("df {p}: {:?}", o.stdout.trim()))?;
    let gib = kib / (1024 * 1024);
    if gib >= MIN_FREE_GIB {
        Ok(format!("{gib} GiB free at {p}"))
    } else {
        Err(format!("{gib} GiB free at {p}: want ≥ {MIN_FREE_GIB}"))
    }
}

/// The `Available` column (KiB) of `df -Pk`'s one data line.
fn parse_df(out: &str) -> Option<u64> {
    out.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn df_output() {
        let out = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/disk3s5 970000000 893000000 36700160 97% /System/Volumes/Data\n";
        assert_eq!(parse_df(out), Some(36_700_160));
        assert_eq!(parse_df("junk"), None);
    }

    #[tokio::test]
    async fn process_and_unknown() {
        let c = doctor("process", None, Path::new("/")).await;
        assert_eq!(
            c[0],
            check("process", "isolation", Ok("none: rehearsal only, needs sandbox.reason".into()))
        );
        assert_eq!(c[1].name, "free-disk");
        let c = doctor("vm", None, Path::new("/")).await;
        assert_eq!(c[0], check("doctor", "provider", Err("unknown provider \"vm\"".into())));
    }
}
