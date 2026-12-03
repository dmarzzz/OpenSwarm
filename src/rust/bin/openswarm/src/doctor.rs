//! `openswarm doctor [spec.toml]`: what this machine has and what a run needs, one line per check,
//! a fix for every failure. With a spec, it checks exactly what that spec needs (its provider,
//! image, world, key file) and exits 1 when the spec cannot run; without one, the native provider.
//! Needs no Rust toolchain.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use openswarm_proto::spec::SwarmSpec;
use serde::Serialize;

use crate::run::{check_key_file, expand_home, DEFAULT_IMAGE};

#[derive(Debug, Clone, Serialize)]
pub struct Line {
    pub area: String,
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

fn line(area: &str, name: &str, r: Result<String, String>) -> Line {
    let (ok, detail) = match r {
        Ok(d) => (true, d),
        Err(d) => (false, d),
    };
    Line { area: area.into(), name: name.into(), ok, detail }
}

/// Every check for `spec` (or, without one, for `provider` / the native provider).
pub async fn checks(
    spec: Option<&Path>,
    provider: Option<String>,
    image: Option<String>,
    runs: &Path,
) -> Vec<Line> {
    let mut out = vec![line(
        "host",
        "os",
        Ok(format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)),
    )];
    let parsed = match spec {
        None => None,
        Some(p) => match (|| -> Result<crate::resolved::ResolvedPlan> {
            let mut spec = SwarmSpec::from_toml(&crate::resolved::read_spec(p)?)
                .map_err(anyhow::Error::msg)?;
            if let Some(image) = &image {
                spec.sandbox.image = Some(image.clone());
            }
            crate::resolved::resolve(
                &spec,
                p.parent().unwrap_or(Path::new(".")),
                crate::resolved::Profile::for_spec(&spec),
            )
        })() {
            Ok(plan) => {
                let s = plan.spec;
                out.push(line(
                    "spec",
                    "parse",
                    Ok(format!(
                        "{}: {} × {} on {}",
                        p.display(),
                        s.agents.count,
                        s.agents.client,
                        s.sandbox.kind
                    )),
                ));
                Some(s)
            }
            Err(e) => {
                out.push(line("spec", "parse", Err(format!("{}: {e:#}", p.display()))));
                return out;
            }
        },
    };
    let kind =
        parsed.as_ref().map(|s| s.sandbox.kind.clone()).or(provider).unwrap_or_else(|| {
            if cfg!(target_os = "macos") { "apple" } else { "firecracker" }.into()
        });
    let image =
        parsed.as_ref().and_then(|s| s.sandbox.image.clone()).or(image).or_else(|| {
            matches!(kind.as_str(), "apple" | "docker").then(|| DEFAULT_IMAGE.to_string())
        });
    // free disk where runs will go: the nearest directory that exists (a first run has no `runs/`
    // yet)
    let disk =
        runs.ancestors().find(|p| p.is_dir()).map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    for c in openswarm_sandbox::doctor::doctor(&kind, image.as_deref(), &disk).await {
        out.push(Line { area: c.provider.into(), name: c.name.into(), ok: c.ok, detail: c.detail });
    }
    if kind == "process" {
        let swarm = std::env::var_os("OPENSWARM_SWARM_BIN").map(PathBuf::from).or_else(|| {
            let me = std::env::current_exe().ok()?;
            Some(me.parent()?.join("swarm"))
        });
        out.push(line(
            "process",
            "swarm-binary",
            match swarm {
                Some(p) if p.is_file() => Ok(p.display().to_string()),
                Some(p) => Err(format!(
                    "{} is missing: cargo build --release -p swarm (or set OPENSWARM_SWARM_BIN)",
                    p.display()
                )),
                None => Err("no swarm binary: set OPENSWARM_SWARM_BIN".into()),
            },
        ));
    }
    if kind == "firecracker" {
        out.push(line(
            "world",
            "guest",
            Ok("native worlds use the verified kit's live/replay guests; no host import".into()),
        ));
    } else {
        out.push(world_host(parsed.as_ref(), spec).await);
    }
    if let Some(s) = &parsed &&
        let Some(k) = &s.gateway.key_file
    {
        let p = expand_home(k);
        // the key itself is never read here, let alone printed
        out.push(line(
            "gateway",
            "key-file",
            check_key_file(&p)
                .map(|()| format!("{}: a private regular file", p.display()))
                .map_err(|e| format!("{e:#}")),
        ));
    } else if let Some(s) = &parsed &&
        kind != "firecracker" &&
        matches!(s.gateway.mode.as_deref(), Some("openai" | "anthropic"))
    {
        out.push(line(
            "gateway",
            "key-file",
            Err("gateway.mode needs gateway.key_file (a 0600 file holding the key)".into()),
        ));
    }
    out.push(viewer(
        std::env::var_os("OPENSWARM_VIZ"),
        crate::support::root().map_err(|e| format!("{e:#}")),
    ));
    out
}

/// The viewer `openswarm view` runs: `OPENSWARM_VIZ` when set, else the copy this binary carries
/// (`src/viewer`, pinned by its `vendor.json`). `viewer_source` in `src/host/oswhost/workflow.py`
/// owns the rule; this line reports it without staging anything.
fn viewer(env: Option<std::ffi::OsString>, carried: Result<PathBuf, String>) -> Line {
    if let Some(p) = env.filter(|p| !p.is_empty()) {
        let p = expand_home(&p.to_string_lossy());
        return line(
            "view",
            "viewer",
            if p.is_file() {
                Ok(format!("OPENSWARM_VIZ={}", p.display()))
            } else {
                Err(format!(
                    "OPENSWARM_VIZ={} is not a file: point it at an openswarm-viewer checkout's \
                     src/viewer/tap/osviz.py, or unset it to use the viewer this openswarm carries",
                    p.display()
                ))
            },
        );
    }
    #[derive(serde::Deserialize)]
    struct Vendor {
        commit: String,
        files: std::collections::BTreeMap<String, serde::de::IgnoredAny>,
    }
    let manifest = match carried {
        Ok(root) => root.join("src/viewer/vendor.json"),
        Err(e) => return line("view", "viewer", Err(e)),
    };
    line(
        "view",
        "viewer",
        match std::fs::read(&manifest).ok().and_then(|b| serde_json::from_slice::<Vendor>(&b).ok())
        {
            Some(v) => Ok(format!(
                "carried: openswarm-viewer {} ({} files; OPENSWARM_VIZ overrides)",
                v.commit.get(..12).unwrap_or(&v.commit),
                v.files.len()
            )),
            None => Err(format!(
                "no carried viewer at {}: rebuild openswarm from a checkout that has src/viewer, \
                 or set OPENSWARM_VIZ to an openswarm-viewer checkout's src/viewer/tap/osviz.py",
                manifest.display()
            )),
        },
    )
}

/// The world program starts: `uv` and the SDK in a checkout, or the installed `openswarm-world`.
async fn world_host(spec: Option<&SwarmSpec>, path: Option<&Path>) -> Line {
    let name = spec.map_or("market", |s| s.world.name.as_str());
    let base =
        path.and_then(Path::parent).map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let hosts = crate::knobs::world_hosts();
    let w = match openswarm_record::world::resolve(name, &base, &hosts) {
        Ok(w) => w,
        Err(e) => return line("world", "host", Err(format!("{e:#}"))),
    };
    if !openswarm_record::world::BUILTIN.contains(&name) {
        // a world of your own never runs on this host: it runs in a Docker world container
        let image = openswarm_record::world::container_image();
        return line(
            "world",
            "host",
            crate::worldbox::ready(&image)
                .map(|()| {
                    format!(
                        "your world runs in a Docker world container ({})",
                        image.split('@').next().unwrap_or(&image)
                    )
                })
                .map_err(|e| format!("{e:#}")),
        );
    }
    if w.via == "carried" {
        return line("world", "host", Ok(format!("carried SDK with {}", w.argv[0])));
    }
    // dev: the same command up to `python`, asked for its version and the SDK's import
    let argv: Vec<String> = if w.via == "dev" {
        let mut a: Vec<String> = w.argv.iter().take_while(|a| *a != "-m").cloned().collect();
        if !a.iter().any(|arg| arg == "-IB") {
            a.push("-IB".into());
        }
        a.extend(["-c".into(), "import sys, openswarm.host; print(sys.version.split()[0])".into()]);
        a
    } else {
        return line("world", "host", Ok(format!("installed: {}", w.argv[0])));
    };
    let run = tokio::process::Command::new(&argv[0]).args(&argv[1..]).kill_on_drop(true).output();
    match tokio::time::timeout(Duration::from_secs(120), run).await {
        Ok(Ok(o)) if o.status.success() => line(
            "world",
            "host",
            Ok(format!(
                "dev: uv + Python {} with the SDK ({})",
                String::from_utf8_lossy(&o.stdout).trim(),
                w.argv[0]
            )),
        ),
        Ok(Ok(o)) => line(
            "world",
            "host",
            Err(format!(
                "uv could not run the SDK: {} (run `uv sync` in the repository)",
                String::from_utf8_lossy(&o.stderr).trim()
            )),
        ),
        Ok(Err(e)) => line("world", "host", Err(format!("{}: {e}", argv[0]))),
        Err(_) => line("world", "host", Err("uv did not answer within 120 s".into())),
    }
}

/// Print the checks; true when all passed.
pub fn print(lines: &[Line], json: bool) -> bool {
    for l in lines {
        if json {
            println!("{}", serde_json::to_string(l).unwrap_or_default());
        } else {
            println!("{} {}/{}: {}", if l.ok { "ok  " } else { "FAIL" }, l.area, l.name, l.detail);
        }
    }
    let bad = lines.iter().filter(|l| !l.ok).count();
    if !json && bad > 0 {
        println!("\n{bad} to fix before this can run (one per FAIL line above).");
    }
    bad == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("osw-doctor-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_viewer_line_names_the_carried_commit_or_the_override() {
        let dir = scratch("viewer");
        std::fs::create_dir_all(dir.join("src/viewer")).unwrap();
        std::fs::write(
            dir.join("src/viewer/vendor.json"),
            r#"{"commit": "a3a55b1f7ace459d55d5677c0c09a5282c46247d", "files": {"tap/osviz.py": {}}}"#,
        )
        .unwrap();
        let carried = viewer(None, Ok(dir.clone()));
        assert!(carried.ok);
        assert_eq!(
            carried.detail,
            "carried: openswarm-viewer a3a55b1f7ace (1 files; OPENSWARM_VIZ overrides)"
        );
        // an empty OPENSWARM_VIZ is unset, as the host workflow reads it
        assert!(viewer(Some("".into()), Ok(dir.clone())).ok);

        let tap = dir.join("osviz.py");
        std::fs::write(&tap, "").unwrap();
        let set = viewer(Some(tap.clone().into()), Err("not used".into()));
        assert!(set.ok);
        assert_eq!(set.detail, format!("OPENSWARM_VIZ={}", tap.display()));

        let missing = viewer(Some(dir.join("absent.py").into()), Ok(dir.clone()));
        assert!(!missing.ok);
        assert!(missing.detail.contains("is not a file"), "{}", missing.detail);

        std::fs::remove_file(dir.join("src/viewer/vendor.json")).unwrap();
        let none = viewer(None, Ok(dir.clone()));
        assert!(!none.ok);
        assert!(none.detail.starts_with("no carried viewer at "), "{}", none.detail);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
