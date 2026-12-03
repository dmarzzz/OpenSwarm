//! cgroup v2 under the guest (`docs/RUST_GUEST.md` §3): one leaf per episode with the recipe's
//! limits, every write read back, the kill/events/procs descriptors opened per leaf, and the
//! emptiness proof. Pure over a root directory, so it is tested against a directory of fake files;
//! the kernel's semantics are the native journeys'.

use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

pub const ROOT: &str = "/sys/fs/cgroup";
/// Where init moves the processes of a root that holds members (a container's namespaced root:
/// cgroup v2 refuses to enable controllers for children of a cgroup with processes in it).
pub const INIT_LEAF: &str = "init";
pub const REQUIRED: &[&str] = &["cpu", "memory", "pids"];

/// Read-only outer limits for the Docker prototype. These bound the whole container, including
/// init and runner; they provide neither an episode budget nor a runner memory reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerLimits {
    pub memory_bytes: u64,
    pub pids: u64,
    pub cpu_quota_us: u64,
    pub cpu_period_us: u64,
}

impl ContainerLimits {
    fn parse(memory: &str, pids: &str, cpu: &str, swap: &str) -> Result<Self, Evidence> {
        let finite = |name: &str, value: &str| {
            value
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| Evidence(format!("container {name} must be finite and nonzero")))
        };
        let cpu: Vec<_> = cpu.split_whitespace().collect();
        if cpu.len() != 2 {
            return Err(Evidence("container cpu.max must have quota and period".into()));
        }
        if swap.trim() != "0" {
            return Err(Evidence("container memory.swap.max must be 0".into()));
        }
        Ok(Self {
            memory_bytes: finite("memory.max", memory)?,
            pids: finite("pids.max", pids)?,
            cpu_quota_us: finite("cpu.max quota", cpu[0])?,
            cpu_period_us: finite("cpu.max period", cpu[1])?,
        })
    }
}

/// Docker must supply a private, read-only cgroup v2 mount. Reading the mounted outer limits
/// does not create or delegate any cgroup. The host independently verifies the requested values.
pub fn container_limits(root: &Path) -> Result<ContainerLimits, Evidence> {
    let mounts = read(Path::new("/proc/self/mountinfo"))?;
    if !readonly_cgroup_mount(&mounts, root) {
        return Err(Evidence("Docker prototype requires a read-only cgroup2 mount".into()));
    }
    ContainerLimits::parse(
        &read(&root.join("memory.max"))?,
        &read(&root.join("pids.max"))?,
        &read(&root.join("cpu.max"))?,
        &read(&root.join("memory.swap.max"))?,
    )
}

fn readonly_cgroup_mount(mounts: &str, root: &Path) -> bool {
    mounts.lines().any(|line| {
        let Some((before, after)) = line.split_once(" - ") else { return false };
        let fields: Vec<_> = before.split_whitespace().collect();
        fields.get(4).is_some_and(|p| Path::new(p) == root) &&
            fields.get(5).is_some_and(|opts| opts.split(',').any(|o| o == "ro")) &&
            after.split_whitespace().next() == Some("cgroup2")
    })
}

/// A limit set for one leaf, as the files want them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub memory_max: String,
    pub pids_max: String,
    pub cpu_max: String,
}

impl Limits {
    pub fn new(mem_mib: u64, pids: u64, cpu_max: &str) -> Limits {
        Limits {
            memory_max: (mem_mib << 20).to_string(),
            pids_max: pids.to_string(),
            cpu_max: cpu_max.to_string(),
        }
    }
    fn files(&self) -> [(&'static str, String); 5] {
        [
            ("memory.max", self.memory_max.clone()),
            ("memory.swap.max", "0".into()),
            ("memory.oom.group", "1".into()),
            ("pids.max", self.pids_max.clone()),
            ("cpu.max", self.cpu_max.clone()),
        ]
    }
}

/// Root-owned observations of a leaf, read after the proof (`Fact::Episode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Observed {
    pub peak_mem_bytes: u64,
    pub oom_kills: u64,
    pub pids_max_events: u64,
    pub cpu_usec: u64,
}

/// The per-leaf descriptors the kill thread holds: it never resolves a path again.
#[derive(Debug)]
pub struct Fds {
    pub kill: File,
    pub events: File,
    pub procs: File,
}

/// Something the proof needed could not be read or written: never "empty", always a failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence(pub String);

impl std::fmt::Display for Evidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn read(p: &Path) -> Result<String, Evidence> {
    std::fs::read_to_string(p).map_err(|e| Evidence(format!("{}: read: {e}", p.display())))
}

/// Write `v` and read the file back; the two must agree byte for byte (trailing newline aside).
fn put(p: &Path, v: &str) -> Result<(), Evidence> {
    std::fs::write(p, v).map_err(|e| Evidence(format!("{}: write {v:?}: {e}", p.display())))?;
    let back = read(p)?;
    if back.trim_end() != v {
        return Err(Evidence(format!(
            "{}: wrote {v:?}, read back {:?}",
            p.display(),
            back.trim_end()
        )));
    }
    Ok(())
}

/// The controllers `cgroup.controllers` lists.
pub fn parse_controllers(s: &str) -> Vec<String> {
    s.split_whitespace().map(String::from).collect()
}

/// `cgroup.events`: `populated 0|1`.
pub fn parse_populated(s: &str) -> Option<bool> {
    s.lines().find_map(|l| l.strip_prefix("populated ")).and_then(|v| match v.trim() {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    })
}

/// `key value` files (`memory.events`, `pids.events`, `cpu.stat`).
pub fn parse_kv(s: &str, key: &str) -> Option<u64> {
    s.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.trim().parse().ok())
}

/// Check the cgroup v2 root has the required controllers and enable them for children (`+cpu
/// +memory +pids`, and `+io` when it exists). Fails closed on anything missing: no episode runs
/// without all three.
pub fn enable_root(root: &Path) -> Result<Vec<String>, Evidence> {
    enable_root_with(root, |p, v| std::fs::write(p, v))
}

/// The pids of a `cgroup.procs` file, one per line.
pub fn parse_pids(s: &str) -> Result<Vec<i32>, Evidence> {
    s.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.parse().map_err(|_| Evidence(format!("cgroup.procs line {l:?} is not a pid"))))
        .collect()
}

/// Move every process of `root` into `root/init` (created if needed); returns how many moved. A
/// pid that has exited since the listing (`ESRCH`) is skipped.
fn evacuate(
    root: &Path,
    write: &mut impl FnMut(&Path, &str) -> std::io::Result<()>,
) -> Result<usize, Evidence> {
    let leaf = root.join(INIT_LEAF);
    if let Err(e) = std::fs::create_dir(&leaf) &&
        e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(Evidence(format!("{}: mkdir: {e}", leaf.display())));
    }
    let procs = leaf.join("cgroup.procs");
    let mut moved = 0;
    for pid in parse_pids(&read(&root.join("cgroup.procs"))?)? {
        match write(&procs, &pid.to_string()) {
            Ok(()) => moved += 1,
            Err(e) if e.raw_os_error() == Some(libc::ESRCH) => {}
            Err(e) => return Err(Evidence(format!("{}: add {pid}: {e}", procs.display()))),
        }
    }
    Ok(moved)
}

/// [`enable_root`] with its writes through `write` (tests stand in for the kernel). When the
/// controllers cannot be enabled because the root holds processes (`EBUSY`: a container's
/// namespaced root), those processes are moved into [`INIT_LEAF`] and the write is tried once more.
/// A true root (Firecracker's) never answers `EBUSY` here and is left as it is.
pub fn enable_root_with(
    root: &Path,
    mut write: impl FnMut(&Path, &str) -> std::io::Result<()>,
) -> Result<Vec<String>, Evidence> {
    let have = parse_controllers(&read(&root.join("cgroup.controllers"))?);
    let missing: Vec<&str> =
        REQUIRED.iter().copied().filter(|c| !have.iter().any(|h| h == c)).collect();
    if !missing.is_empty() {
        return Err(Evidence(format!(
            "cgroup.controllers lacks {}: have [{}]",
            missing.join(", "),
            have.join(" ")
        )));
    }
    let mut enable: Vec<&str> = REQUIRED.to_vec();
    if have.iter().any(|h| h == "io") {
        enable.push("io");
    }
    let line = enable.iter().map(|c| format!("+{c}")).collect::<Vec<_>>().join(" ");
    let p = root.join("cgroup.subtree_control");
    match write(&p, &line) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
            let moved = evacuate(root, &mut write)?;
            write(&p, &line).map_err(|e| {
                Evidence(format!(
                    "{}: write {line:?}: {e} (after moving {moved} processes to {INIT_LEAF}/)",
                    p.display()
                ))
            })?;
        }
        Err(e) => return Err(Evidence(format!("{}: write {line:?}: {e}", p.display()))),
    }
    // the kernel reads back bare names; a fake root echoes the `+name` tokens, which is accepted
    // too
    let back = parse_controllers(&read(&p)?);
    for c in &enable {
        if !back.iter().any(|b| b.trim_start_matches('+') == *c) {
            return Err(Evidence(format!(
                "{}: {c} not enabled after writing {line:?}",
                p.display()
            )));
        }
    }
    // The root cgroup has no `cgroup.events` (and no `cgroup.kill`): the kernel gives those to
    // non-root cgroups only. They are required where the proof lives, on every leaf this init
    // creates (`open_fds` fails without them; `wait_empty` reads `populated 0` through that
    // descriptor). The root itself only needs `cgroup.procs`.
    if !root.join("cgroup.procs").exists() {
        return Err(Evidence(format!("{}/cgroup.procs is missing", root.display())));
    }
    Ok(enable.into_iter().map(String::from).collect())
}

pub struct Leaf {
    pub dir: PathBuf,
}

impl Leaf {
    /// `mkdir <root>/<name>` and write every limit, each read back.
    pub fn create(root: &Path, name: &str, limits: &Limits) -> Result<Leaf, Evidence> {
        let dir = root.join(name);
        std::fs::create_dir(&dir)
            .map_err(|e| Evidence(format!("{}: mkdir: {e}", dir.display())))?;
        let leaf = Leaf { dir };
        for (f, v) in limits.files() {
            put(&leaf.dir.join(f), &v)?;
        }
        if leaf.dir.join("io.max").exists() {
            // tmpfs is not io-accounted; the file is written so a future block device is bounded,
            // not relied on
            let _ = std::fs::write(leaf.dir.join("io.max"), "");
        }
        Ok(leaf)
    }

    /// Open the descriptors the kill path uses (`O_CLOEXEC`: `File` opens are).
    pub fn open_fds(&self) -> Result<Fds, Evidence> {
        let open = |f: &str, w: bool| {
            OpenOptions::new()
                .read(!w)
                .write(w)
                .open(self.dir.join(f))
                .map_err(|e| Evidence(format!("{}/{f}: open: {e}", self.dir.display())))
        };
        Ok(Fds {
            kill: open("cgroup.kill", true)?,
            events: open("cgroup.events", false)?,
            procs: open("cgroup.procs", false)?,
        })
    }

    pub fn add_pid(&self, pid: i32) -> Result<(), Evidence> {
        let p = self.dir.join("cgroup.procs");
        std::fs::write(&p, pid.to_string())
            .map_err(|e| Evidence(format!("{}: add {pid}: {e}", p.display())))
    }

    /// The pids in the leaf, through the open descriptor.
    pub fn pids(fds: &mut Fds) -> Result<Vec<i32>, Evidence> {
        let s = reread(&mut fds.procs).map_err(|e| Evidence(format!("cgroup.procs: {e}")))?;
        s.split_whitespace()
            .map(|t| {
                t.parse::<i32>().map_err(|_| Evidence(format!("cgroup.procs: {t:?} is not a pid")))
            })
            .collect()
    }

    pub fn populated(fds: &mut Fds) -> Result<bool, Evidence> {
        let s = reread(&mut fds.events).map_err(|e| Evidence(format!("cgroup.events: {e}")))?;
        parse_populated(&s)
            .ok_or_else(|| Evidence(format!("cgroup.events: no populated line in {s:?}")))
    }

    /// `SIGKILL` the whole leaf through the open descriptor.
    pub fn kill(fds: &mut Fds) -> Result<(), Evidence> {
        fds.kill.write_all(b"1").map_err(|e| Evidence(format!("cgroup.kill: {e}")))
    }

    pub fn observe(&self) -> Result<Observed, Evidence> {
        let d = &self.dir;
        Ok(Observed {
            peak_mem_bytes: read(&d.join("memory.peak"))?.trim().parse().unwrap_or(0),
            oom_kills: parse_kv(&read(&d.join("memory.events"))?, "oom_kill ").unwrap_or(0),
            pids_max_events: parse_kv(&read(&d.join("pids.events"))?, "max ").unwrap_or(0),
            cpu_usec: parse_kv(&read(&d.join("cpu.stat"))?, "usage_usec ").unwrap_or(0),
        })
    }

    pub fn remove(&self) -> Result<(), Evidence> {
        std::fs::remove_dir(&self.dir)
            .map_err(|e| Evidence(format!("{}: rmdir: {e}", self.dir.display())))
    }

    /// The leaf's path as `/proc/<pid>/cgroup` names it (`0::/<name>`).
    pub fn proc_name(&self, root: &Path) -> String {
        format!(
            "0::/{}",
            self.dir.strip_prefix(root).map(|p| p.display().to_string()).unwrap_or_default()
        )
    }
}

fn reread(f: &mut File) -> std::io::Result<String> {
    f.seek(SeekFrom::Start(0))?;
    let mut s = String::new();
    f.read_to_string(&mut s)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prototype_outer_limits_require_finite_cpu_memory_pids_and_no_swap() {
        assert_eq!(
            ContainerLimits::parse("536870912\n", "320", "50000 100000", "0\n").unwrap(),
            ContainerLimits {
                memory_bytes: 536870912,
                pids: 320,
                cpu_quota_us: 50000,
                cpu_period_us: 100000,
            }
        );
        for (memory, pids, cpu, swap) in [
            ("max", "320", "50000 100000", "0"),
            ("1024", "0", "50000 100000", "0"),
            ("1024", "max", "50000 100000", "0"),
            ("1024", "320", "max 100000", "0"),
            ("1024", "320", "50000 0", "0"),
            ("1024", "320", "50000 100000 extra", "0"),
            ("1024", "320", "50000 100000", "max"),
            ("1024", "320", "50000 100000", "1"),
        ] {
            assert!(ContainerLimits::parse(memory, pids, cpu, swap).is_err());
        }
    }

    #[test]
    fn prototype_cgroup_mount_must_be_exact_read_only_v2() {
        let mount = "22 1 0:21 / /sys/fs/cgroup ro,nosuid,nodev,noexec - cgroup2 cgroup rw\n";
        assert!(readonly_cgroup_mount(mount, Path::new(ROOT)));
        assert!(!readonly_cgroup_mount(&mount.replace("ro,nosuid", "rw,nosuid"), Path::new(ROOT)));
        assert!(!readonly_cgroup_mount(&mount.replace("cgroup2", "cgroup"), Path::new(ROOT)));
        assert!(!readonly_cgroup_mount(mount, Path::new("/sys/fs/cgroup/other")));
    }

    fn fake_root(controllers: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "openswarm-cg-{}-{}",
            std::process::id(),
            rand_tag()
        ));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("cgroup.controllers"), controllers).unwrap();
        std::fs::write(d.join("cgroup.subtree_control"), "").unwrap();
        // as on a real kernel: the root cgroup has cgroup.procs but no cgroup.events or cgroup.kill
        std::fs::write(d.join("cgroup.procs"), "").unwrap();
        d
    }

    fn rand_tag() -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64
    }

    /// A fake kernel: the subtree_control file echoes what was written, as the real one does.
    fn enable_fake(root: &Path) -> Result<Vec<String>, Evidence> {
        enable_root(root)
    }

    #[test]
    fn root_needs_cpu_memory_and_pids() {
        let d = fake_root("cpuset cpu io memory pids\n");
        assert_eq!(enable_fake(&d).unwrap(), ["cpu", "memory", "pids", "io"]);
        assert_eq!(
            std::fs::read_to_string(d.join("cgroup.subtree_control")).unwrap(),
            "+cpu +memory +pids +io"
        );
        let d2 = fake_root("cpu memory\n");
        let e = enable_fake(&d2).unwrap_err();
        assert!(e.0.contains("lacks pids"), "{e}");
        // a root without cgroup.events is the normal case and passes (the leaves must have it); a
        // root without cgroup.procs cannot hold anything and is refused
        let d3 = fake_root("cpu memory pids\n");
        assert!(!d3.join("cgroup.events").exists());
        assert!(enable_fake(&d3).is_ok(), "no cgroup.events on the root is fine");
        std::fs::remove_file(d3.join("cgroup.procs")).unwrap();
        assert!(enable_fake(&d3).unwrap_err().0.contains("cgroup.procs is missing"));
        let _ = std::fs::remove_dir_all(d3);
        let _ = std::fs::remove_dir_all(d);
        let _ = std::fs::remove_dir_all(d2);
    }

    #[test]
    fn pids_parse_one_per_line() {
        assert_eq!(parse_pids("1\n42\n\n 7 \n").unwrap(), [1, 42, 7]);
        assert_eq!(parse_pids("").unwrap(), Vec::<i32>::new());
        assert!(parse_pids("1\nx\n").unwrap_err().0.contains("\"x\""));
    }

    /// A fake kernel for the subtree write: `EBUSY` while the root's `cgroup.procs` lists anyone,
    /// moves pids between `cgroup.procs` files (one vanished pid answers `ESRCH`), and records
    /// every write.
    fn busy_kernel(
        root: PathBuf,
        log: std::rc::Rc<std::cell::RefCell<Vec<String>>>,
    ) -> impl FnMut(&Path, &str) -> std::io::Result<()> {
        move |p: &Path, v: &str| {
            log.borrow_mut().push(format!("{} {v}", p.strip_prefix(&root).unwrap().display()));
            let root_procs = root.join("cgroup.procs");
            if p.ends_with("cgroup.subtree_control") {
                if !std::fs::read_to_string(&root_procs)?.trim().is_empty() {
                    return Err(std::io::Error::from_raw_os_error(libc::EBUSY));
                }
                return std::fs::write(p, v);
            }
            let left: Vec<String> = std::fs::read_to_string(&root_procs)?
                .lines()
                .filter(|l| l.trim() != v)
                .map(String::from)
                .collect();
            std::fs::write(&root_procs, left.iter().map(|l| format!("{l}\n")).collect::<String>())?;
            if v == "999" {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            let mut f = OpenOptions::new().create(true).append(true).open(p)?;
            writeln!(f, "{v}")
        }
    }

    #[test]
    fn a_root_with_members_moves_them_to_init_and_retries_once() {
        let d = fake_root("cpu io memory pids\n");
        std::fs::write(d.join("cgroup.procs"), "1\n17\n999\n").unwrap();
        let log = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let got = enable_root_with(&d, busy_kernel(d.clone(), log.clone())).unwrap();
        assert_eq!(got, ["cpu", "memory", "pids", "io"]);
        assert_eq!(
            *log.borrow(),
            [
                "cgroup.subtree_control +cpu +memory +pids +io",
                "init/cgroup.procs 1",
                "init/cgroup.procs 17",
                "init/cgroup.procs 999",
                "cgroup.subtree_control +cpu +memory +pids +io",
            ]
        );
        assert_eq!(std::fs::read_to_string(d.join("init/cgroup.procs")).unwrap(), "1\n17\n");
        // a true root: the first write succeeds and nothing moves
        let t = fake_root("cpu memory pids\n");
        let log = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        enable_root_with(&t, busy_kernel(t.clone(), log.clone())).unwrap();
        assert_eq!(*log.borrow(), ["cgroup.subtree_control +cpu +memory +pids"]);
        assert!(!t.join(INIT_LEAF).exists());
        // still busy after the move (something keeps joining): one retry, then the error
        let b = fake_root("cpu memory pids\n");
        std::fs::write(b.join("cgroup.procs"), "5\n").unwrap();
        let mut n = 0;
        let e = enable_root_with(&b, |p, _| {
            n += 1;
            if p.ends_with("cgroup.subtree_control") {
                Err(std::io::Error::from_raw_os_error(libc::EBUSY))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(n, 3, "write, one move, one retry");
        assert!(e.0.contains("after moving 1 processes to init/"), "{e}");
        // another error is not retried
        let o = fake_root("cpu memory pids\n");
        let e = enable_root_with(&o, |_, _| Err(std::io::Error::from_raw_os_error(libc::EACCES)))
            .unwrap_err();
        assert!(!o.join(INIT_LEAF).exists(), "{e}");
        for x in [d, t, b, o] {
            let _ = std::fs::remove_dir_all(x);
        }
    }

    #[test]
    fn a_leaf_writes_exact_limits_and_reads_them_back() {
        let d = fake_root("cpu memory pids\n");
        // a fake leaf: mkdir works on any filesystem; the limit files are created by the write
        let lim = Limits::new(512, 256, "50000 100000");
        let leaf = Leaf::create(&d, "episode-1", &lim).unwrap();
        for (f, v) in [
            ("memory.max", "536870912"),
            ("memory.swap.max", "0"),
            ("memory.oom.group", "1"),
            ("pids.max", "256"),
            ("cpu.max", "50000 100000"),
        ] {
            assert_eq!(std::fs::read_to_string(leaf.dir.join(f)).unwrap(), v);
        }
        assert_eq!(leaf.proc_name(&d), "0::/episode-1");
        // the proof files: missing cgroup.procs is an evidence failure, never "empty"
        assert!(leaf.open_fds().unwrap_err().0.contains("cgroup.kill"));
        std::fs::write(leaf.dir.join("cgroup.kill"), "").unwrap();
        std::fs::write(leaf.dir.join("cgroup.events"), "populated 1\n").unwrap();
        std::fs::write(leaf.dir.join("cgroup.procs"), "41\n42\n").unwrap();
        let mut fds = leaf.open_fds().unwrap();
        assert_eq!(Leaf::pids(&mut fds).unwrap(), [41, 42]);
        assert!(Leaf::populated(&mut fds).unwrap());
        std::fs::write(leaf.dir.join("cgroup.events"), "populated 0\n").unwrap();
        std::fs::write(leaf.dir.join("cgroup.procs"), "").unwrap();
        assert!(!Leaf::populated(&mut fds).unwrap(), "re-read through the same descriptor");
        assert!(Leaf::pids(&mut fds).unwrap().is_empty());
        std::fs::write(leaf.dir.join("cgroup.procs"), "x\n").unwrap();
        assert!(Leaf::pids(&mut fds).unwrap_err().0.contains("not a pid"));
        Leaf::kill(&mut fds).unwrap();
        assert_eq!(std::fs::read_to_string(leaf.dir.join("cgroup.kill")).unwrap(), "1");
        assert!(
            leaf.observe().unwrap_err().0.contains("memory.peak"),
            "an unreadable observation is an error"
        );
        std::fs::write(leaf.dir.join("memory.peak"), "1048576\n").unwrap();
        std::fs::write(leaf.dir.join("memory.events"), "low 0\nhigh 0\nmax 3\noom 1\noom_kill 1\n")
            .unwrap();
        std::fs::write(leaf.dir.join("pids.events"), "max 7\n").unwrap();
        std::fs::write(leaf.dir.join("cpu.stat"), "usage_usec 1234\nuser_usec 1000\n").unwrap();
        assert_eq!(
            leaf.observe().unwrap(),
            Observed { peak_mem_bytes: 1048576, oom_kills: 1, pids_max_events: 7, cpu_usec: 1234 }
        );
        for f in std::fs::read_dir(&leaf.dir).unwrap() {
            std::fs::remove_file(f.unwrap().path()).unwrap();
        }
        leaf.remove().unwrap();
        assert!(!leaf.dir.exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn parsers() {
        assert_eq!(parse_populated("populated 1\nfrozen 0\n"), Some(true));
        assert_eq!(parse_populated("frozen 0\n"), None);
        assert_eq!(parse_kv("max 3\n", "max "), Some(3));
        assert_eq!(parse_controllers(" cpu  memory\n"), ["cpu", "memory"]);
    }
}
