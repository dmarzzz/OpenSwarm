//! `openswarm run --on docker`: the project's own spec, run on this machine in Docker, the same
//! spec `run --on do` takes to Firecracker. Only the sandbox changes: `sandbox.kind = "docker"`
//! with its recorded reason (a shared kernel: prototyping only, and the record says so). The
//! world is the project's; a world of your own runs in its Docker world container, never on
//! this host. A real model's key is the one `openswarm key set` stored; `--mock` runs the mock
//! model instead. Nothing else of the spec is changed, so a run here and a run on a cloud host
//! are the same experiment on different sandboxes.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use toml::Value;

/// The reason every derived spec records.
pub const REASON: &str =
    "local development with `openswarm run --on docker`: shared kernel, prototyping only";

/// What `run --on docker` takes.
#[derive(Debug, Clone)]
pub struct Opts {
    pub spec: PathBuf,
    pub runs: PathBuf,
    pub mock: bool,
    pub image: Option<String>,
    pub plan: bool,
    pub ready_timeout: std::time::Duration,
    pub endgame_timeout: std::time::Duration,
}

/// The derived spec: the project's, with the Docker sandbox and the key.
pub fn derive(text: &str, keys: &Path, mock: bool) -> Result<(String, Vec<String>)> {
    let mut v: Value = toml::from_str(text).context("the spec does not parse")?;
    let t = v.as_table_mut().context("the spec is not a table")?;
    let mut notes = Vec::new();
    let count =
        t.get("agents").and_then(|a| a.get("count")).and_then(Value::as_integer).unwrap_or(1);
    let sandbox = t
        .entry("sandbox")
        .or_insert_with(|| Value::Table(Default::default()))
        .as_table_mut()
        .context("[sandbox] is not a table")?;
    let was = sandbox.get("kind").and_then(Value::as_str).unwrap_or("firecracker").to_string();
    sandbox.insert("kind".into(), Value::String("docker".into()));
    sandbox.insert("reason".into(), Value::String(REASON.into()));
    // Docker starts containers side by side; the native profile's serial starts are a PIT-lock
    // workaround that does not apply here
    sandbox.insert("start_parallel".into(), Value::Integer(count.clamp(1, 8)));
    notes.push(format!("sandbox: docker (the project says {was}; only the sandbox changes)"));
    let gateway = t
        .entry("gateway")
        .or_insert_with(|| Value::Table(Default::default()))
        .as_table_mut()
        .context("[gateway] is not a table")?;
    let mode = gateway.get("mode").and_then(Value::as_str).unwrap_or("mock").to_string();
    if mock {
        gateway.insert("mode".into(), Value::String("mock".into()));
        gateway.remove("key_file");
        notes.push(format!("model: mock (--mock; the project says {mode})"));
    } else if mode != "mock" && !gateway.contains_key("key_file") {
        let key = keys.join(format!("{mode}.key"));
        if !key.is_file() {
            bail!(
                "no {mode} key: `openswarm key set {mode} < KEYFILE` stores it (stdin only), or `--mock` \
                 runs the mock model"
            );
        }
        gateway.insert("key_file".into(), Value::String(key.display().to_string()));
        notes.push(format!("model: {mode}, key from openswarm key set"));
    }
    Ok((toml::to_string(&v)?, notes))
}

/// Run it.
pub async fn run(o: Opts) -> Result<i32> {
    let text = std::fs::read_to_string(&o.spec).with_context(|| {
        format!("{}: no spec here (openswarm new NAME first)", o.spec.display())
    })?;
    let keys = crate::host::config_dir()?.join("keys");
    let (derived, notes) = derive(&text, &keys, o.mock)?;
    // beside the project's spec, so its relative world path and its lock resolve unchanged
    let dir = o.spec.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let path = dir.join(".openswarm.docker.toml");
    std::fs::write(&path, &derived).with_context(|| format!("write {}", path.display()))?;
    for n in &notes {
        eprintln!("openswarm --on docker: {n}");
    }
    if o.plan {
        let p = crate::resolved::load(&path, None, None)?;
        println!("{}", serde_json::to_string_pretty(&p)?);
        return Ok(0);
    }
    let image = o.image.clone().unwrap_or_else(|| crate::run::DEFAULT_IMAGE.to_string());
    guest_image_ready(&image)?;
    let client = toml::from_str::<Value>(&derived)?
        .get("agents")
        .and_then(|a| a.get("client"))
        .and_then(Value::as_str)
        .unwrap_or("scripted")
        .to_string();
    if !matches!(client.as_str(), "scripted" | "command") &&
        !image_launches(&image)?.contains(&client)
    {
        bail!(
            "the guest image {image} has no {client} launch (on Apple silicon `openswarm guest build` adds the pinned \
             aarch64 nanocodex when `gh` can read the repository's release, or takes --nanocodex PATH)"
        );
    }
    let live = Live::start(&o.runs);
    let code = crate::run::run(crate::run::Opts {
        rid: None,
        spec: path,
        runs: o.runs.clone(),
        image: o.image,
        ready_timeout: o.ready_timeout,
        endgame_timeout: o.endgame_timeout,
        deployment: None,
        evidence: PathBuf::from(".runs/rust-migration/native"),
        no_archive: false,
    })
    .await;
    drop(live);
    code
}

/// The live API for this run, as `scripts/prototype.py` starts it: `openswarm provider` over the
/// runs directory, and `openswarm collector` for the run directory as soon as it appears. Both
/// are this binary, end with the run, and never touch the run itself (they read its records).
struct Live {
    children: std::sync::Arc<std::sync::Mutex<Vec<std::process::Child>>>,
}

impl Live {
    fn start(runs: &Path) -> Option<Live> {
        use std::io::BufRead as _;
        let me = std::env::current_exe().ok()?;
        std::fs::create_dir_all(runs).ok()?;
        let mut provider = std::process::Command::new(&me)
            .args(["provider", "--bind", "127.0.0.1:0", "--runs"])
            .arg(runs)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let mut line = String::new();
        let mut out = std::io::BufReader::new(provider.stdout.take()?);
        let _ = out.read_line(&mut line);
        let addr = serde_json::from_str::<serde_json::Value>(&line).ok()?["provider"]
            .as_str()?
            .to_string();
        eprintln!(
            "openswarm --on docker: live API http://{addr} (openswarm.events/1: /v1/watch lists the run, \
             /v1/runs/RUN/stream follows it; ends with the run)"
        );
        let children = std::sync::Arc::new(std::sync::Mutex::new(vec![provider]));
        let before: std::collections::BTreeSet<_> =
            std::fs::read_dir(runs).ok()?.flatten().map(|e| e.file_name()).collect();
        let (runs, kids) = (runs.to_path_buf(), children.clone());
        std::thread::spawn(move || {
            for _ in 0..600 {
                std::thread::sleep(std::time::Duration::from_millis(200));
                let Ok(rd) = std::fs::read_dir(&runs) else { continue };
                let new =
                    rd.flatten().find(|e| !before.contains(&e.file_name()) && e.path().is_dir());
                if let Some(e) = new {
                    if let Ok(c) = std::process::Command::new(&me)
                        .arg("collector")
                        .arg(e.path())
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                    {
                        kids.lock().map(|mut k| k.push(c)).ok();
                    }
                    return;
                }
            }
        });
        Some(Live { children })
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Ok(mut kids) = self.children.lock() {
            // the collector first: it finishes its last poll on its own once the run seals
            std::thread::sleep(std::time::Duration::from_millis(500));
            for c in kids.iter_mut() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

/// The launch rows the image's manifest (`/etc/openswarm/launches.json`) lists.
fn image_launches(image: &str) -> Result<Vec<String>> {
    let out = std::process::Command::new("docker")
        .args([
            "run",
            "--rm",
            "--network",
            "none",
            "--entrypoint",
            "/bin/cat",
            image,
            "/etc/openswarm/launches.json",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .context("docker run (reading the image's launch manifest)")?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    Ok(v["rows"].as_object().map(|r| r.keys().cloned().collect()).unwrap_or_default())
}

/// The agents' guest image is in Docker's store; if not, say how to build it.
fn guest_image_ready(image: &str) -> Result<()> {
    let ok = std::process::Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Id}}", image])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        if image != crate::run::DEFAULT_IMAGE {
            bail!(
                "no guest image {image} in Docker: `openswarm guest build --tag {image}` makes it"
            );
        }
        // the first local run on this machine: build it (Docker only, a couple of minutes, once)
        eprintln!("openswarm --on docker: no guest image yet; building {image} once (`openswarm guest build`)");
        let code =
            crate::guest::build(&crate::guest::Opts { tag: image.to_string(), nanocodex: None })?;
        if code != 0 {
            bail!("openswarm guest build exited {code}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = "name = \"t\"\n[world]\nname = \"world/world.py:W\"\n[agents]\ncount = 20\n\
                        client = \"nanocodex\"\n[sandbox]\nkind = \"firecracker\"\nstart_parallel = 1\n\
                        [gateway]\nmode = \"openai\"\nmodels = [\"gpt-6-luna\"]\n";

    #[test]
    fn only_the_sandbox_and_the_key_change() {
        let keys = std::env::temp_dir().join(format!("osw-local-keys-{}", std::process::id()));
        std::fs::create_dir_all(&keys).unwrap();
        let e = derive(SPEC, &keys, false).unwrap_err().to_string();
        assert!(e.contains("openswarm key set openai") && e.contains("--mock"), "{e}");
        std::fs::write(keys.join("openai.key"), "sk-test").unwrap();
        let (text, _) = derive(SPEC, &keys, false).unwrap();
        let v: Value = toml::from_str(&text).unwrap();
        assert_eq!(v["sandbox"]["kind"].as_str(), Some("docker"));
        assert_eq!(v["sandbox"]["reason"].as_str(), Some(REASON));
        assert_eq!(v["sandbox"]["start_parallel"].as_integer(), Some(8));
        assert_eq!(
            v["gateway"]["key_file"].as_str(),
            Some(keys.join("openai.key").to_str().unwrap())
        );
        assert_eq!(v["world"]["name"].as_str(), Some("world/world.py:W"));
        assert_eq!(v["agents"]["count"].as_integer(), Some(20));
        let (text, _) = derive(SPEC, &keys, true).unwrap();
        let v: Value = toml::from_str(&text).unwrap();
        assert_eq!(v["gateway"]["mode"].as_str(), Some("mock"));
        assert!(v["gateway"].get("key_file").is_none());
        let _ = std::fs::remove_dir_all(&keys);
    }
}
