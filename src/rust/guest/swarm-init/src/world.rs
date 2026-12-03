//! The world role (`src/docs/RUST_WORLD_GUESTS.md` §3b/3e/3f, C7's lane at c7b123f): no runner, no
//! control channel, no edge. A built-in world (`settings.world`) lives in the root image; a custom
//! bundle (`settings.bundle_sha256`) arrives on a second read-only raw drive
//! (`openswarm.world-drive.v1`, `src/docs/WORLD_DRIVES.md`, never mounted) whose document must have
//! exactly the registered digest before anything parses it (the drive's own sha is the helper's
//! artifact hash, a separate thing); it is written into a root-owned 0555 tmpfs. The SDK is always
//! the root image's pinned site-packages, never the bundle's: its digest comes from root-owned
//! image provenance. Init emits one `Fact::World` after `launches` and before `ready`, with the
//! interpreter's executable sha256 (the manifest row, verified on the descriptor) and the SDK
//! digest; both must equal the recipe's pins or the guest fails closed. Then it runs the pinned
//! world host on one relayed vsock stream (port 4002) in one cgroup leaf and, on stream EOF, exit
//! or deadline, kills the leaf, proves it empty and emits `episode`, then `done` and `survivors`
//! (`main.rs`), so the host STOPs only after. The plan is pure and tested; the run needs Linux.

use crate::{
    cgroup::{Leaf, Limits},
    facts::Facts,
    manifest::Manifest,
    settings::Settings,
};
use std::{path::Path, sync::Arc, time::Instant};

/// The manifest row a world guest execs (C7's world image puts the interpreter there).
pub const ROW: &str = "world-host";
/// The custom world's raw drive (read, never mounted), and the tmpfs its document is written into
/// (root 0555). The tmpfs lives under init's own `/run` tmpfs: the root image is mounted read-only
/// and ships no mount points (neither the Nix nor the Docker image), so a directory at `/mnt` or
/// `/` cannot be created at boot (the first live custom-world run, mapint-mock2, failed exactly
/// so).
pub const BUNDLE_DRIVE: &str = "/dev/vdb";
pub const BUNDLE_DIR: &str = "/run/bundle";
/// The bundle's document, whose canonical digest is what the recipe registered.
pub const BUNDLE_JSON: &str = "bundle.json";
/// Root-owned image provenance: the pinned SDK's sha256, written by the world image build (never by
/// the bundle).
pub const SDK_PROVENANCE: &str = "/etc/openswarm/sdk.sha256";
/// The world program's hash seed: pinned, so set and str-hash order is the same in the live and the
/// replay guest (and in `openswarm play`'s first game). Read from the environment, which is why
/// the interpreter runs `-sPB` (isolated but for `-E`; init builds the whole environment) and not
/// `-IB`.
pub const PYTHON_ENV: [(&str, &str); 1] = [("PYTHONHASHSEED", "0")];
/// The world program's stderr is kept under this many bytes; past it the episode is an overflow.
pub const STDERR_CAP: u64 = 1 << 20;

/// Everything the run does, decided before anything is touched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub argv: Vec<String>,
    pub limits: Limits,
    /// The world role binds no control socket and starts no runner.
    pub control_socket: bool,
    /// stdio: the one relayed stream, dialled to the host's CID on this port.
    pub stdio_port: u32,
    /// `""` for a built-in world; the registered canonical `bundle.json` digest for a custom
    /// bundle.
    pub bundle_sha256: String,
    pub python_sha256: String,
    pub sdk_sha256: String,
    pub cpu_limit_s: u64,
}

impl Plan {
    pub fn new(s: &Settings, m: &Manifest) -> Result<Plan, String> {
        if !s.role.is_world() {
            return Err("not a world role".into());
        }
        let row = m.row(ROW)?;
        let python_sha256 = s.python_sha256.clone().ok_or("python_sha256 is required")?;
        if row.sha256 != python_sha256 {
            return Err(format!(
                "manifest row {ROW} has sha256 {}, the recipe pins {python_sha256}",
                row.sha256
            ));
        }
        let mut argv = vec![row.path.clone(), "-sPB".into(), "-m".into(), "openswarm.host".into()];
        let bundle_sha256 = match (&s.world, &s.bundle_sha256) {
            (Some(name), None) => {
                argv.extend(["--world".to_string(), name.clone()]);
                String::new()
            }
            (None, Some(digest)) => {
                let entry = s.entry.clone().ok_or("a custom bundle needs entry")?;
                argv.extend(["--bundle".to_string(), BUNDLE_DIR.into(), "--entry".into(), entry]);
                digest.clone()
            }
            _ => return Err("exactly one of world or bundle_sha256".into()),
        };
        Ok(Plan {
            argv,
            limits: Limits::new(s.mem_mib, s.pids, &s.cpu_quota.as_cgroup()),
            control_socket: false,
            stdio_port: openswarm_proto::VSOCK_WORLD_PORT,
            bundle_sha256,
            python_sha256,
            sdk_sha256: s.sdk_sha256.clone().ok_or("sdk_sha256 is required")?,
            cpu_limit_s: s.episode_timeout_s,
        })
    }
}

/// The order of root facts a world guest emits, for the host's reader and this module's test.
#[allow(dead_code)]
pub const FACT_ORDER: &[&str] =
    &["facts", "launches", "timing", "world", "probe", "ready", "episode", "done", "survivors"];

/// Why the one episode ended, named for `done`.
pub fn end_reason(stream_eof: bool, exited: Option<i32>, deadline: bool) -> &'static str {
    match (stream_eof, exited, deadline) {
        (true, _, _) => "world stream closed by the host",
        (_, Some(_), _) => "world program exited",
        (_, _, true) => "world deadline",
        _ => "world ended",
    }
}

/// The SDK digest from root-owned provenance: 64 lowercase hex, root's, in a root-only directory.
pub fn read_sdk_provenance(path: &Path) -> Result<String, String> {
    let s = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let d = s.trim();
    if d.len() != 64 || !d.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) {
        return Err(format!("{}: not a lowercase sha256", path.display()));
    }
    Ok(d.to_string())
}

#[cfg(target_os = "linux")]
pub fn run(s: &Settings, m: Arc<Manifest>, facts: &Facts, cg_root: &Path, t0: Instant) -> String {
    use crate::{
        cohort,
        episode::{check_status, wait_empty, PROOF_LIMIT},
        probes, reaper, seccomp,
        settings::{AGENT_GID, AGENT_UID},
        sys,
    };
    use openswarm_proto::{EpisodeState, Fact};
    use std::{
        ffi::CString,
        io::{Read, Write},
        os::{
            fd::AsRawFd,
            unix::fs::{DirBuilderExt, OpenOptionsExt},
        },
        sync::atomic::Ordering,
        time::Duration,
    };

    let plan = match Plan::new(s, &m) {
        Ok(p) => p,
        Err(e) => return e,
    };
    // a custom bundle: the raw world drive (WORLD_DRIVES.md) must hold exactly the registered
    // document; its digest is checked before anything parses it, and nothing mounts the drive
    if !plan.bundle_sha256.is_empty() {
        if Path::new(PARTITION_PROBE).exists() {
            return "world drive: the kernel found a partition table".into();
        }
        let Some(drive_sha256) = s.drive_sha256.as_deref() else {
            return "a custom bundle needs drive_sha256".into();
        };
        let doc = match std::fs::File::open(BUNDLE_DRIVE) {
            Ok(mut dev) => match read_drive(&mut dev, drive_sha256, &plan.bundle_sha256) {
                Ok(doc) => doc,
                Err(e) => return e,
            },
            Err(e) => return format!("{BUNDLE_DRIVE}: {e}"),
        };
        if let Err(e) = std::fs::DirBuilder::new().recursive(true).mode(0o755).create(BUNDLE_DIR) {
            return format!("{BUNDLE_DIR}: {e}");
        }
        let tmpfs = format!("size={}m,mode=0555", s.bundle_mib);
        if let Err(e) = sys::mount("tmpfs", BUNDLE_DIR, "tmpfs", false, &tmpfs) {
            return format!("mount {BUNDLE_DIR}: {e}");
        }
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(Path::new(BUNDLE_DIR).join(BUNDLE_JSON))
            .and_then(|mut f| f.write_all(&doc));
        if let Err(e) = written {
            return format!("unpack bundle: {e}");
        }
    }
    // the interpreter: opened, checked and hashed on its descriptor now, so `python` is a verified
    // digest at emission (the same descriptor is what gets exec'd later)
    let row = match m.row(ROW) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let pinned = match crate::manifest::pinned::open(row) {
        Ok(p) => p,
        Err(e) => return e,
    };
    // the SDK pin, from root-owned provenance in the image; never from anything the bundle or the
    // program says
    let sdk = match read_sdk_provenance(Path::new(SDK_PROVENANCE)) {
        Ok(d) if d == plan.sdk_sha256 => d,
        Ok(d) => return format!("image SDK provenance {d} is not the recipe's {}", plan.sdk_sha256),
        Err(e) => return e,
    };
    let _ = facts.push(Fact::World {
        bundle_sha256: plan.bundle_sha256.clone(),
        python: row.sha256.clone(),
        sdk_sha256: sdk,
    });
    // the role's probes: the world root's (no edge forwarder: `no-edge` in place of the edge-API
    // probes), and the agent-side set for a world tree (no runner to attack, no edge, no vsock)
    if let Some(f) =
        crate::run_probes(s, facts, None, probes::Who::WorldRoot, probes::Who::WorldAgent)
    {
        return f;
    }
    match cohort::kill_all(AGENT_UID) {
        Ok((_, 0)) => {}
        Ok((_, n)) => return format!("{n} processes of uid {AGENT_UID} survived the probes"),
        Err(e) => return format!("cohort scan: {e}"),
    }
    let _ = facts.push(Fact::Ready);
    let _ = facts.push(Fact::Timing { phase: "ready".into(), ms: t0.elapsed().as_millis() as u64 });
    // the one relayed stream: dialled once; the helper rejects a second connection and cancels the
    // VM
    let relay = match sys::vsock_connect(sys::VMADDR_CID_HOST, plan.stdio_port) {
        Ok(fd) => fd,
        Err(e) => return format!("world stream: dial host port {}: {e}", plan.stdio_port),
    };
    let leaf = match Leaf::create(cg_root, "world", &plan.limits) {
        Ok(l) => l,
        Err(e) => return format!("world cgroup: {e}"),
    };
    let mut fds = match leaf.open_fds() {
        Ok(f) => f,
        Err(e) => return format!("world cgroup: {e}"),
    };
    let (err_r, err_w) = match std::io::pipe() {
        Ok(p) => p,
        Err(e) => return format!("pipe: {e}"),
    };
    let err_path = format!("{}/world-stderr", crate::settings::EPISODES_DIR);
    let err_file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&err_path)
    {
        Ok(f) => f,
        Err(e) => return format!("{err_path}: {e}"),
    };
    let argv_c: Vec<CString> =
        plan.argv.iter().map(|a| CString::new(a.as_bytes()).expect("no NUL")).collect();
    let env_c: Vec<CString> = s
        .client_env()
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .chain(PYTHON_ENV)
        .map(|(k, v)| CString::new(format!("{k}={v}")).expect("no NUL"))
        .collect();
    let cwd = CString::new(if plan.bundle_sha256.is_empty() { "/" } else { BUNDLE_DIR })
        .expect("constant");
    let filter = match seccomp::Arch::native() {
        Some(a) => seccomp::build(a, seccomp::Role::Agent),
        None => return "unsupported arch".into(),
    };
    let spawn = sys::Spawn {
        exe: pinned.fd.as_raw_fd(),
        argv: &argv_c,
        env: &env_c,
        cwd: &cwd,
        stdin: relay.as_raw_fd(),
        stdout: relay.as_raw_fd(),
        stderr: err_w.as_raw_fd(),
        drop: sys::Drop {
            uid: AGENT_UID,
            gid: AGENT_GID,
            nproc: s.pids,
            nofile: s.nofile,
            fsize: s.fsize_mib << 20,
            mem: None,
            cpu_s: Some(plan.cpu_limit_s),
        },
        filter: &filter,
        pre_drop_fd_check: false,
    };
    let gated = match sys::spawn_pinned(&spawn) {
        Ok(g) => g,
        Err(e) => return format!("fork: {e}"),
    };
    reaper::want(gated.pid);
    drop(err_w);
    let pid = gated.pid;
    let placed = (|| -> Result<(), String> {
        leaf.add_pid(pid).map_err(|e| e.0)?;
        sys::release(&gated.gate, b'C').map_err(|e| format!("gate C: {e}"))?;
        sys::await_ready(&gated.ready, 5_000).map_err(|e| format!("ready: {e}"))?;
        check_status(&sys::proc_status(pid).map_err(|e| e.to_string())?, AGENT_UID)?;
        let fd_list = sys::fd_list(pid).map_err(|e| e.to_string())?;
        if fd_list != sys::CHILD_FDS {
            return Err(format!("pid {pid} holds descriptors {fd_list:?}"));
        }
        sys::release(&gated.gate, b'E').map_err(|e| format!("gate E: {e}"))
    })();
    drop(pinned);
    if let Err(why) = placed {
        let _ = Leaf::kill(&mut fds);
        let _ = reaper::wait(pid, PROOF_LIMIT);
        let _ = wait_empty(&mut fds, PROOF_LIMIT);
        let _ = leaf.remove();
        return format!("world program refused: {why}");
    }
    // stderr under a budget; the overflow ends the episode
    let overflow = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stderr_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
    {
        let (overflow, bytes) = (overflow.clone(), stderr_bytes.clone());
        let mut file = err_file;
        let mut r = err_r;
        let _ = std::thread::Builder::new().name("world-stderr".into()).spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                let n = match r.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                let total = bytes.fetch_add(n as u64, Ordering::SeqCst) + n as u64;
                if total <= STDERR_CAP {
                    let _ = file.write_all(&buf[..n]);
                } else {
                    overflow.store(true, Ordering::SeqCst);
                }
            }
        });
    }
    // supervise: the stream's hang-up, the program's exit, the deadline, a stderr overflow
    let deadline = t0 + Duration::from_secs(s.episode_timeout_s);
    let mut status = None;
    let mut eof = false;
    let mut hit_deadline = false;
    let mut why_overflow = false;
    loop {
        if let Some(x) = reaper::take(pid) {
            status = Some(x);
            break;
        }
        if sys::hung_up(relay.as_raw_fd()) {
            eof = true;
            break;
        }
        if overflow.load(Ordering::SeqCst) {
            why_overflow = true;
            break;
        }
        if Instant::now() >= deadline {
            hit_deadline = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut state = EpisodeState::Exited;
    if status.is_none() {
        if let Ok(pids) = Leaf::pids(&mut fds) {
            for p in pids {
                let _ = sys::kill_term(p);
            }
        }
        status = reaper::wait(pid, Duration::from_secs(s.grace_s));
        state = if hit_deadline { EpisodeState::Deadline } else { EpisodeState::Cancelled };
    }
    let kill = Leaf::kill(&mut fds);
    if status.is_none() {
        status = reaper::wait(pid, PROOF_LIMIT);
    }
    let (exit_code, signal) = status.map(reaper::decode).unwrap_or((None, None));
    let empty = kill.and_then(|_| wait_empty(&mut fds, PROOF_LIMIT));
    let cgroup_empty = matches!(empty, Ok(true));
    let (escaped, agent_procs) = cohort::kill_all(AGENT_UID).unwrap_or((0, u64::MAX));
    if !cgroup_empty || escaped > 0 || agent_procs > 0 {
        state = EpisodeState::ProofFailed;
    } else if signal.is_some() && state == EpisodeState::Exited {
        state = EpisodeState::Signaled;
    }
    let obs = leaf.observe().unwrap_or_default();
    let _ = leaf.remove();
    let _ = facts.push(Fact::Episode {
        n: 1,
        launch: "world".into(),
        state,
        exit_code,
        signal,
        ms: t0.elapsed().as_millis() as u64,
        stdout_bytes: 0,
        stderr_bytes: stderr_bytes.load(Ordering::SeqCst),
        truncated: why_overflow,
        peak_mem_bytes: obs.peak_mem_bytes,
        oom_kills: obs.oom_kills,
        pids_max_events: obs.pids_max_events,
        cpu_usec: obs.cpu_usec,
        escaped,
        cgroup_empty,
        agent_procs,
    });
    if why_overflow {
        return "world stderr overflow".into();
    }
    if state == EpisodeState::ProofFailed {
        return "world episode: proof failed".into();
    }
    // a deadline names itself: the lifetime and its anchor, not just "world deadline"
    if hit_deadline && !eof && exit_code.is_none() {
        return format!("world guest lifetime reached after {} s since boot", s.episode_timeout_s);
    }
    end_reason(eof, exit_code, hit_deadline).into()
}

#[cfg(not(target_os = "linux"))]
pub fn run(
    s: &Settings,
    m: Arc<Manifest>,
    _facts: &Facts,
    _cg_root: &Path,
    _t0: Instant,
) -> String {
    match Plan::new(s, &m) {
        Ok(_) => "world guests run on Linux only".into(),
        Err(e) => e,
    }
}

/// Read the raw world drive (`openswarm_bundle::drive`, `src/docs/WORLD_DRIVES.md`): the whole
/// device, at most `MAX_WORLD_DRIVE + 1` bytes, hashed against the registered `drive_sha256`
/// before a single byte (the header included) is decoded; only then the strict decode and the
/// document digest. Returns the canonical `bundle.json` bytes.
pub fn read_drive(
    dev: &mut impl std::io::Read,
    drive_sha256: &str,
    bundle_sha256: &str,
) -> Result<Vec<u8>, String> {
    use openswarm_bundle::drive;
    use std::io::Read;
    let mut bytes = Vec::new();
    dev.take(drive::MAX_WORLD_DRIVE as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("world drive: {e}"))?;
    let d = drive::verify(&bytes, drive_sha256, bundle_sha256).map_err(|e| e.to_string())?;
    Ok(d.document)
}

/// The kernel must not have found a partition table on the world drive (a detector: the real
/// control is the drive's 64 KiB host-written header and the boot arguments, which never say
/// `gpt`).
pub const PARTITION_PROBE: &str = "/sys/block/vdb/vdb1";

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const PY: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SDK: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
    const BUNDLE: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

    fn settings(pairs: &[(&str, &str)]) -> Settings {
        let mut all = vec![
            ("OPENSWARM_AGENT", "world-1"),
            ("OPENSWARM_MEM_MIB", "256"),
            ("OPENSWARM_CPU_QUOTA", "50000 100000"),
            ("OPENSWARM_PIDS", "32"),
            ("OPENSWARM_WORK_MIB", "32"),
            ("OPENSWARM_TMP_MIB", "16"),
            ("OPENSWARM_EPISODES", "1"),
            ("OPENSWARM_PYTHON_SHA256", PY),
            ("OPENSWARM_SDK_SHA256", SDK),
        ];
        all.extend_from_slice(pairs);
        let env =
            crate::settings::from_env(all.iter().map(|(k, v)| (k.to_string(), v.to_string())))
                .unwrap();
        Settings::resolve(BTreeMap::new(), env).unwrap()
    }

    fn manifest() -> Manifest {
        Manifest::parse(
            format!(
                r#"{{"v":1,"arch":"{}","rows":{{"swarm":{{"path":"/usr/local/bin/swarm","sha256":"{}"}},"world-host":{{"path":"/opt/python/bin/python3.12","sha256":"{PY}"}}}}}}"#,
                crate::manifest::ARCH,
                "a".repeat(64),
            )
            .as_bytes(),
        )
        .unwrap()
    }

    #[test]
    fn a_built_in_world_needs_no_bundle_and_passes_stdio_on_4002() {
        let p = Plan::new(
            &settings(&[("OPENSWARM_ROLE", "world"), ("OPENSWARM_WORLD", "market")]),
            &manifest(),
        )
        .unwrap();
        assert!(!p.control_socket);
        assert_eq!(p.stdio_port, 4002);
        assert_eq!(
            p.argv,
            ["/opt/python/bin/python3.12", "-sPB", "-m", "openswarm.host", "--world", "market"]
        );
        assert_eq!(p.bundle_sha256, "", "a built-in has no bundle digest");
        assert_eq!((p.python_sha256.as_str(), p.sdk_sha256.as_str()), (PY, SDK));
        assert_eq!(p.limits, Limits::new(256, 32, "50000 100000"));
    }

    #[test]
    fn the_world_interpreter_reads_the_pinned_hash_seed() {
        // `-I` implies `-E`, which ignores PYTHONHASHSEED: the flags must leave the environment
        // readable and the environment must pin the seed (both world guests run this plan)
        let p = Plan::new(
            &settings(&[("OPENSWARM_ROLE", "world"), ("OPENSWARM_WORLD", "market")]),
            &manifest(),
        )
        .unwrap();
        assert!(!p.argv[1].contains('I') && !p.argv[1].contains('E'), "{:?}", p.argv);
        assert_eq!(PYTHON_ENV, [("PYTHONHASHSEED", "0")]);
        // and a real interpreter under those flags hashes the same in two processes
        let hash = |seed_env: bool| {
            let mut c = std::process::Command::new("python3");
            c.args([p.argv[1].as_str(), "-c", "print(hash('openswarm'))"]).env_clear();
            if seed_env {
                c.envs(PYTHON_ENV);
            }
            c.output().ok().filter(|o| o.status.success()).map(|o| o.stdout)
        };
        let Some(first) = hash(true) else { return }; // no python3 here: the flags are still checked
        assert_eq!(hash(true), Some(first));
        assert_ne!(
            (0..4).filter_map(|_| hash(false)).collect::<std::collections::BTreeSet<_>>().len(),
            1,
            "without the pin the hash is randomised (so the pin is what makes it equal)"
        );
    }

    #[test]
    fn a_custom_bundle_names_its_registered_digest_and_entry() {
        let s = settings(&[
            ("OPENSWARM_ROLE", "world-replay"),
            ("OPENSWARM_BUNDLE_SHA256", BUNDLE),
            ("OPENSWARM_DRIVE_SHA256", BUNDLE),
            ("OPENSWARM_ENTRY", "world.main:World"),
        ]);
        let p = Plan::new(&s, &manifest()).unwrap();
        assert_eq!(
            p.argv,
            [
                "/opt/python/bin/python3.12",
                "-sPB",
                "-m",
                "openswarm.host",
                "--bundle",
                "/run/bundle",
                "--entry",
                "world.main:World"
            ]
        );
        assert_eq!(p.bundle_sha256, BUNDLE);
        // the root image is read-only: the unpack point must be creatable inside init's /run tmpfs
        assert!(
            BUNDLE_DIR.starts_with("/run/") && !BUNDLE_DIR[5..].contains('/'),
            "{BUNDLE_DIR} is not directly under /run"
        );
    }

    #[test]
    fn the_plan_refuses_a_wrong_interpreter_pin_or_role_or_row() {
        let agent = Settings::resolve(
            BTreeMap::new(),
            crate::settings::from_env(
                [
                    ("OPENSWARM_AGENT", "a"),
                    ("OPENSWARM_MEM_MIB", "1"),
                    ("OPENSWARM_CPU_QUOTA", "50000 100000"),
                    ("OPENSWARM_PIDS", "1"),
                    ("OPENSWARM_WORK_MIB", "1"),
                    ("OPENSWARM_TMP_MIB", "1"),
                ]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string())),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(Plan::new(&agent, &manifest()).unwrap_err(), "not a world role");
        let wrong_pin = settings(&[
            ("OPENSWARM_ROLE", "world"),
            ("OPENSWARM_WORLD", "m"),
            ("OPENSWARM_PYTHON_SHA256", &"e".repeat(64)),
        ]);
        assert!(Plan::new(&wrong_pin, &manifest()).unwrap_err().contains("the recipe pins"));
        let no_row = Manifest::parse(
            format!(r#"{{"v":1,"arch":"{}","rows":{{"swarm":{{"path":"/usr/local/bin/swarm","sha256":"{}"}}}}}}"#, crate::manifest::ARCH, "a".repeat(64)).as_bytes(),
        )
        .unwrap();
        assert!(Plan::new(
            &settings(&[("OPENSWARM_ROLE", "world"), ("OPENSWARM_WORLD", "m")]),
            &no_row
        )
        .unwrap_err()
        .contains("no launch-manifest row \"world-host\""));
    }

    const ECHO: &[u8] = include_bytes!("../../../tests/fixtures/bundle-echo/bundle.json");

    #[test]
    fn the_raw_drive_is_hashed_before_it_is_parsed() {
        use openswarm_bundle::drive;
        let good = drive::encode(ECHO).unwrap();
        let (pin, doc) = (drive::sha256(&good), drive::sha256(ECHO));
        assert_eq!(read_drive(&mut &good[..], &pin, &doc).unwrap(), ECHO);
        // a swapped drive: a valid bundle, another world
        let other = String::from_utf8(ECHO.to_vec()).unwrap().replace("Echo", "Ohce");
        let swapped = drive::encode(other.as_bytes()).unwrap();
        let e = read_drive(&mut &swapped[..], &pin, &doc).unwrap_err();
        assert!(e.starts_with("world drive sha256 ") && e.contains(&pin), "{e}");
        // a wrong registered digest, of the drive or of the document
        let e = read_drive(&mut &good[..], &"0".repeat(64), &doc).unwrap_err();
        assert!(e.contains("is not the registered"), "{e}");
        let e = read_drive(&mut &good[..], &pin, &"0".repeat(64)).unwrap_err();
        assert!(e.starts_with("world drive digest "), "{e}");
        // garbage no decoder accepts is refused on the hash, never decoded, unless registered
        let mut junk = good;
        junk[0] = b'X';
        junk[drive::HEADER] = b'[';
        let e = read_drive(&mut &junk[..], &pin, &doc).unwrap_err();
        assert!(e.starts_with("world drive sha256 "), "the hash comes first: {e}");
        let e = read_drive(&mut &junk[..], &drive::sha256(&junk), &doc).unwrap_err();
        assert!(e.contains("bad header"), "only a registered drive reaches the decoder: {e}");
        // an oversized device is refused after reading one byte past the bound
        let big = vec![0u8; drive::MAX_WORLD_DRIVE + 4096];
        let e = read_drive(&mut &big[..], &pin, &doc).unwrap_err();
        assert!(e.contains("larger than"), "{e}");
    }

    #[test]
    fn sdk_provenance_is_a_lowercase_sha256_file() {
        let d = std::env::temp_dir().join(format!("openswarm-sdk-{}", std::process::id()));
        std::fs::write(&d, format!("{SDK}\n")).unwrap();
        assert_eq!(read_sdk_provenance(&d).unwrap(), SDK);
        std::fs::write(&d, "not-a-digest\n").unwrap();
        assert!(read_sdk_provenance(&d).unwrap_err().contains("not a lowercase sha256"));
        let _ = std::fs::remove_file(&d);
        assert!(read_sdk_provenance(Path::new("/nonexistent/sdk.sha256")).is_err());
    }

    #[test]
    fn limits_read_back_from_a_leaf() {
        let root = std::env::temp_dir().join(format!("openswarm-world-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let p = Plan::new(
            &settings(&[("OPENSWARM_ROLE", "world"), ("OPENSWARM_WORLD", "m")]),
            &manifest(),
        )
        .unwrap();
        let leaf = Leaf::create(&root, "world", &p.limits).unwrap();
        assert_eq!(std::fs::read_to_string(leaf.dir.join("memory.max")).unwrap(), "268435456");
        assert_eq!(std::fs::read_to_string(leaf.dir.join("pids.max")).unwrap(), "32");
        assert_eq!(std::fs::read_to_string(leaf.dir.join("cpu.max")).unwrap(), "50000 100000");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn eof_names_the_end_and_the_facts_come_in_order() {
        assert_eq!(end_reason(true, None, false), "world stream closed by the host");
        assert_eq!(end_reason(false, Some(0), false), "world program exited");
        assert_eq!(end_reason(false, None, true), "world deadline");
        assert_eq!(FACT_ORDER[..2], ["facts", "launches"]);
        assert_eq!(FACT_ORDER.last(), Some(&"survivors"));
        let i = |k: &str| FACT_ORDER.iter().position(|x| *x == k).unwrap();
        assert!(i("launches") < i("world") && i("world") < i("ready") && i("ready") < i("episode"));
        assert!(crate::cgroup::REQUIRED.contains(&"pids"));
    }
}
