//! Durable ownership records for template VMs and restored clones, and the recovery sweeper
//! (`docs/RUST_SNAPSHOTS.md` §4).
//!
//! A record is written (temp, fsync, rename, directory fsync) **before** the VM is dispatched and
//! removed only after its STOP read back complete. It names every resource by the jail id the
//! helper chose: the jail directory, the cgroup, the network namespace, the UID claim whose token
//! is that id, the template staging directory and the facts directory. Nothing is found by
//! globbing, by pid or by UID: anything no record names is `foreign` and never touched.
//!
//! [`observe`] is read-only. [`recover`] reclaims one record's resources only when every
//! observation is known: the cgroup through `cgroup.kill` and `populated 0`, the jail and
//! directories at their recorded paths, the namespace by recorded name, and the UID claim only
//! when its token equals the record and no process of that UID exists anywhere (a live process is a
//! refusal, never a kill target). An unreadable record, an `Unknown` observation, a differing
//! claim token or two records naming one id leave everything in place and report why.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

pub const RECORD_VERSION: &str = "openswarm.ownership.v1";
const KILL_WAIT: Duration = Duration::from_secs(10);

/// What a record owns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnedKind {
    /// A root-initiated template build VM.
    Template,
    /// A restored clone (parked or bound).
    Clone,
}

/// One owned VM, durable before dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnershipRecord {
    pub version: String,
    /// The jail id (`os-…`, `os-tpl-…`); every resource name derives from it.
    pub id: String,
    pub kind: OwnedKind,
    pub template_id: Option<String>,
    /// Extra directories the record owns (template staging, the facts directory).
    pub dirs: Vec<PathBuf>,
}

/// The roots every name resolves under. Production: [`Roots::native`].
#[derive(Debug, Clone)]
pub struct Roots {
    /// `<state dir>/ownership`
    pub records: PathBuf,
    pub jail_base: PathBuf,
    pub cgroup_parent: PathBuf,
    pub netns_dir: PathBuf,
    pub claim_base: PathBuf,
    pub proc_root: PathBuf,
    /// The pinned `ip` binary for `ip netns delete`; `None` only in portable tests, where the
    /// namespace is a plain file.
    pub ip: Option<PathBuf>,
}

impl Roots {
    /// Records live under the root jail base (`<jail base>/ownership`), outside the helper's
    /// receipt directory, whose reader refuses unknown entries.
    pub fn native(jail_base: &Path, ip: PathBuf) -> Self {
        Self {
            records: jail_base.join("ownership"),
            jail_base: jail_base.into(),
            cgroup_parent: "/sys/fs/cgroup/firecracker".into(),
            netns_dir: "/run/netns".into(),
            claim_base: "/var/lib/openswarm-lifecycle".into(),
            proc_root: "/proc".into(),
            ip: Some(ip),
        }
    }

    fn jail(&self, id: &str) -> PathBuf {
        self.jail_base.join("firecracker").join(id)
    }

    fn cgroup(&self, id: &str) -> PathBuf {
        self.cgroup_parent.join(id)
    }

    fn netns(&self, id: &str) -> PathBuf {
        self.netns_dir.join(id)
    }

    /// Recovery receipts: a sibling of the records directory (`ownership-receipts`), never inside
    /// it, so a receipt can never be read as a record.
    pub fn receipts(&self) -> PathBuf {
        let name = self
            .records
            .file_name()
            .map_or_else(|| "ownership".into(), |n| n.to_string_lossy().into_owned());
        self.records.with_file_name(format!("{name}-receipts"))
    }

    fn record_path(&self, id: &str) -> PathBuf {
        self.records.join(format!("{id}.json"))
    }
}

/// One resource as seen now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Observation {
    Present,
    Absent,
    Unknown,
}

/// A record's resources as observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Observed {
    pub id: String,
    pub jail: Observation,
    pub cgroup: Observation,
    pub netns: Observation,
    /// The claimed UID whose token equals the id, if any.
    pub uid: Option<u32>,
    pub claim: Observation,
    /// Processes of the claimed UID anywhere on the host.
    pub uid_processes: Observation,
    pub dirs: Vec<Observation>,
}

impl Observed {
    pub fn all_absent(&self) -> bool {
        [self.jail, self.cgroup, self.netns, self.claim, self.uid_processes]
            .iter()
            .chain(&self.dirs)
            .all(|o| *o == Observation::Absent)
    }

    fn any_unknown(&self) -> bool {
        [self.jail, self.cgroup, self.netns, self.claim, self.uid_processes]
            .iter()
            .chain(&self.dirs)
            .any(|o| *o == Observation::Unknown)
    }
}

/// What a sweep or recovery found, per record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RecoveryReport {
    pub observed: Vec<Observed>,
    /// Records reclaimed, read back all-`Absent` and removed.
    pub recovered: Vec<String>,
    /// Records left in place, with the reason.
    pub unresolved: Vec<(String, String)>,
    /// Unreadable or malformed record files (never deleted).
    pub unreadable: Vec<String>,
}

impl RecoveryReport {
    /// The helper admits only when nothing is unresolved or unreadable.
    pub fn clean(&self) -> bool {
        self.unresolved.is_empty() && self.unreadable.is_empty()
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Write a record durably; refuses an existing one (an id is never reissued).
pub fn write(roots: &Roots, record: &OwnershipRecord) -> io::Result<()> {
    if !valid_id(&record.id) || record.version != RECORD_VERSION {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad ownership record"));
    }
    private_dir(&roots.records)?;
    let path = roots.record_path(&record.id);
    if fs::symlink_metadata(&path).is_ok() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "ownership record exists"));
    }
    let tmp = roots.records.join(format!(".{}.tmp", record.id));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&tmp)?;
    f.write_all(&serde_json::to_vec(record)?)?;
    f.sync_all()?;
    fs::rename(&tmp, &path)?;
    fs::File::open(&roots.records)?.sync_all()
}

/// A root-private (0700) directory, created if missing.
fn private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) {
        Ok(()) => fs::set_permissions(dir, fs::Permissions::from_mode(0o700)),
        Err(e) => Err(e),
    }
}

/// The jail allocator's lock (`<claim base>/uids/.lock`, the one `firecracker::claim_uid` and
/// `release_uid` hold): a claim is never released while an allocation or release runs.
fn lock_uids(roots: &Roots) -> io::Result<fs::File> {
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(roots.claim_base.join("uids").join(".lock"))?;
    f.lock()?;
    Ok(f)
}

/// Remove a record after its owner proved cleanup complete.
pub fn remove(roots: &Roots, id: &str) -> io::Result<()> {
    match fs::remove_file(roots.record_path(id)) {
        Ok(()) => fs::File::open(&roots.records)?.sync_all(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Every record file: parsed records and the names of unreadable ones.
pub fn list(roots: &Roots) -> io::Result<(Vec<OwnershipRecord>, Vec<String>)> {
    let mut records = Vec::new();
    let mut bad = Vec::new();
    let entries = match fs::read_dir(&roots.records) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((records, bad)),
        Err(e) => return Err(e),
    };
    let mut names: Vec<_> = entries.flatten().map(|e| e.file_name()).collect();
    names.sort();
    for name in names {
        let name = name.to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".json") else {
            if !name.starts_with('.') {
                bad.push(name);
            }
            continue;
        };
        let parsed = fs::read(roots.records.join(&name))
            .ok()
            .and_then(|b| serde_json::from_slice::<OwnershipRecord>(&b).ok())
            .filter(|r| r.id == id && r.version == RECORD_VERSION && valid_id(id));
        match parsed {
            Some(r) => records.push(r),
            None => bad.push(name),
        }
    }
    Ok((records, bad))
}

fn exists(p: &Path) -> Observation {
    match fs::symlink_metadata(p) {
        Ok(_) => Observation::Present,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Observation::Absent,
        Err(_) => Observation::Unknown,
    }
}

/// The UID claimed under this exact token, by reading the claim files (never guessing).
pub(crate) fn claimed_uid(roots: &Roots, id: &str) -> (Option<u32>, Observation) {
    let dir = roots.claim_base.join("uids");
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (None, Observation::Absent),
        Err(_) => return (None, Observation::Unknown),
    };
    let mut found = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Ok(uid) = name.parse::<u32>() else { continue };
        match fs::read_to_string(e.path()) {
            Ok(token) if token.trim() == id => found.push(uid),
            Ok(_) => {}
            Err(_) => return (None, Observation::Unknown),
        }
    }
    match found.as_slice() {
        [] => (None, Observation::Absent),
        [uid] => (Some(*uid), Observation::Present),
        _ => (None, Observation::Unknown),
    }
}

/// Whether any process of `uid` exists, from `/proc/*/status` (read-only; never a kill list).
fn uid_processes(roots: &Roots, uid: Option<u32>) -> Observation {
    let Some(uid) = uid else { return Observation::Absent };
    let Ok(entries) = fs::read_dir(&roots.proc_root) else { return Observation::Unknown };
    for e in entries.flatten() {
        if !e.file_name().to_string_lossy().bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(status) = fs::read_to_string(e.path().join("status")) else { continue };
        let uids = status.lines().find_map(|l| l.strip_prefix("Uid:"));
        if uids.is_some_and(|u| u.split_whitespace().any(|v| v == uid.to_string())) {
            return Observation::Present;
        }
    }
    Observation::Absent
}

/// Observe one record's resources (read-only).
pub fn observe(roots: &Roots, r: &OwnershipRecord) -> Observed {
    let (uid, claim) = claimed_uid(roots, &r.id);
    Observed {
        id: r.id.clone(),
        jail: exists(&roots.jail(&r.id)),
        cgroup: exists(&roots.cgroup(&r.id)),
        netns: exists(&roots.netns(&r.id)),
        uid,
        claim,
        uid_processes: uid_processes(roots, uid),
        dirs: r.dirs.iter().map(|d| exists(d)).collect(),
    }
}

/// The observe-only sweep: every record, nothing changed.
pub fn sweep(roots: &Roots) -> io::Result<RecoveryReport> {
    let (records, unreadable) = list(roots)?;
    let mut report = RecoveryReport { unreadable, ..Default::default() };
    for r in &records {
        let o = observe(roots, r);
        if !o.all_absent() {
            report.unresolved.push((r.id.clone(), "owned resources present".into()));
        }
        report.observed.push(o);
    }
    Ok(report)
}

fn kill_cgroup(cg: &Path, rmdir_all: bool) -> Result<(), String> {
    fs::write(cg.join("cgroup.kill"), "1").map_err(|e| format!("cgroup.kill: {e}"))?;
    let t0 = Instant::now();
    loop {
        let events = fs::read_to_string(cg.join("cgroup.events")).unwrap_or_default();
        if events.lines().any(|l| l.trim() == "populated 0") {
            break;
        }
        if t0.elapsed() > KILL_WAIT {
            return Err("cgroup still populated after cgroup.kill".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if rmdir_all { fs::remove_dir_all(cg) } else { fs::remove_dir(cg) }
        .map_err(|e| format!("rmdir cgroup: {e}"))
}

/// Explicit recovery (the `recover` subcommand, run only while no helper runs): reclaim each
/// record whose observations are all known, read back all-`Absent`, then remove the record and
/// leave a recovery receipt beside the records. Anything else is left in place with its reason.
pub fn recover(roots: &Roots) -> io::Result<RecoveryReport> {
    let (records, unreadable) = list(roots)?;
    let mut report = RecoveryReport { unreadable, ..Default::default() };
    if !report.unreadable.is_empty() {
        // Unreadable ownership could name anything: refuse the whole pass.
        for r in &records {
            report.unresolved.push((r.id.clone(), "an unreadable record blocks recovery".into()));
        }
        return Ok(report);
    }
    let mut ids = BTreeMap::new();
    for r in &records {
        *ids.entry(r.id.clone()).or_insert(0) += 1;
    }
    for r in &records {
        let before = observe(roots, r);
        let why = if ids[&r.id] > 1 {
            Some("two records name one id".to_string())
        } else if before.any_unknown() {
            Some(format!("unknown observation: {before:?}"))
        } else {
            reclaim(roots, r, &before).err()
        };
        let after = observe(roots, r);
        match why {
            None if after.all_absent() => {
                let receipts = roots.receipts();
                let receipt = receipts.join(format!("recovered-{}.json", r.id));
                let body = serde_json::json!({"record": r, "before": before, "after": after});
                let written = private_dir(&receipts)
                    .and_then(|_| fs::write(&receipt, serde_json::to_vec(&body)?))
                    .and_then(|_| remove(roots, &r.id));
                match written {
                    Ok(()) => report.recovered.push(r.id.clone()),
                    Err(e) => report.unresolved.push((r.id.clone(), format!("receipt: {e}"))),
                }
            }
            None => report.unresolved.push((r.id.clone(), format!("readback: {after:?}"))),
            Some(why) => report.unresolved.push((r.id.clone(), why)),
        }
        report.observed.push(after);
    }
    Ok(report)
}

fn reclaim(roots: &Roots, r: &OwnershipRecord, o: &Observed) -> Result<(), String> {
    let test_fs = roots.ip.is_none();
    if o.cgroup == Observation::Present {
        kill_cgroup(&roots.cgroup(&r.id), test_fs)?;
    }
    if o.jail == Observation::Present {
        // A crashed helper can leave its artifact bind mounts behind; removing a mount point fails
        // busy, so they are detached first.
        if !test_fs {
            openswarm_sandbox::firecracker::unbind_jail(&roots.jail(&r.id).join("root"))
                .map_err(|e| format!("jail mounts: {e:#}"))?;
        }
        fs::remove_dir_all(roots.jail(&r.id)).map_err(|e| format!("jail: {e}"))?;
    }
    if o.netns == Observation::Present {
        match &roots.ip {
            Some(ip) => {
                let st = std::process::Command::new(ip)
                    .args(["netns", "delete", &r.id])
                    .env_clear()
                    .status()
                    .map_err(|e| format!("ip netns delete: {e}"))?;
                if !st.success() {
                    return Err(format!("ip netns delete: {st}"));
                }
            }
            None => fs::remove_file(roots.netns(&r.id)).map_err(|e| format!("netns: {e}"))?,
        }
    }
    for d in &r.dirs {
        match fs::remove_dir_all(d) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", d.display())),
        }
    }
    // The claim goes last, under the allocator's lock, and only with no process of its UID.
    if let Some(uid) = o.uid {
        let _lock = lock_uids(roots).map_err(|e| format!("uid allocator lock: {e}"))?;
        if uid_processes(roots, Some(uid)) != Observation::Absent {
            return Err(format!("a process of uid {uid} is alive or unobservable: not released"));
        }
        let claim = roots.claim_base.join("uids").join(uid.to_string());
        if fs::read_to_string(&claim).map_err(|e| format!("claim: {e}"))?.trim() != r.id {
            return Err("claim token changed".into());
        }
        fs::remove_file(&claim).map_err(|e| format!("claim: {e}"))?;
        let marker = roots.claim_base.join("firecracker").join(&r.id);
        match fs::remove_dir(&marker) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("claim marker: {e}")),
        }
    }
    Ok(())
}

/// A machine under a durable ownership record: written before the inner start dispatches
/// anything, cleared only after the inner STOP read back complete.
pub(crate) struct Recorded {
    pub inner: std::sync::Arc<dyn crate::server::Machine>,
    pub roots: Roots,
    pub record: OwnershipRecord,
}

impl crate::server::Machine for Recorded {
    fn start(
        &self,
    ) -> crate::server::Task<'_, anyhow::Result<openswarm_sandbox::firecracker::StartupReadback>>
    {
        Box::pin(async move {
            let (roots, record) = (self.roots.clone(), self.record.clone());
            tokio::task::spawn_blocking(move || write(&roots, &record)).await??;
            self.inner.start().await
        })
    }

    fn interrupt(&self) -> anyhow::Result<()> {
        self.inner.interrupt()
    }

    fn cleanup(&self) -> crate::server::Task<'_, anyhow::Result<crate::protocol::HostReadback>> {
        Box::pin(async move {
            let proof = self.inner.cleanup().await?;
            if proof.complete() {
                remove(&self.roots, &self.record.id)?;
            }
            Ok(proof)
        })
    }

    fn bind_realtime_s(&self) -> Option<i64> {
        self.inner.bind_realtime_s()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots() -> Roots {
        let base = std::env::temp_dir().join(format!(
            "os-own-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        for d in [
            "records",
            "jails/firecracker",
            "cg",
            "netns",
            "claims/uids",
            "claims/firecracker",
            "proc",
        ] {
            fs::create_dir_all(base.join(d)).unwrap();
        }
        Roots {
            records: base.join("records"),
            jail_base: base.join("jails"),
            cgroup_parent: base.join("cg"),
            netns_dir: base.join("netns"),
            claim_base: base.join("claims"),
            proc_root: base.join("proc"),
            ip: None,
        }
    }

    fn record(id: &str) -> OwnershipRecord {
        OwnershipRecord {
            version: RECORD_VERSION.into(),
            id: id.into(),
            kind: OwnedKind::Clone,
            template_id: Some("t".into()),
            dirs: Vec::new(),
        }
    }

    /// Lay down what a crashed helper leaves: jail, cgroup (already empty), netns, claim.
    fn orphan(r: &Roots, id: &str, uid: u32) {
        fs::create_dir_all(r.jail(id).join("root")).unwrap();
        fs::create_dir_all(r.cgroup(id)).unwrap();
        fs::write(r.cgroup(id).join("cgroup.events"), "populated 0\nfrozen 0\n").unwrap();
        fs::write(r.netns(id), "").unwrap();
        fs::write(r.claim_base.join("uids").join(uid.to_string()), id).unwrap();
        fs::create_dir_all(r.claim_base.join("firecracker").join(id)).unwrap();
    }

    fn process(r: &Roots, pid: u32, uid: u32) {
        let d = r.proc_root.join(pid.to_string());
        fs::create_dir_all(&d).unwrap();
        fs::write(
            d.join("status"),
            format!("Name:\tfirecracker\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
    }

    #[test]
    fn record_round_trip_and_ids_are_never_reissued() {
        let r = roots();
        write(&r, &record("os-a")).unwrap();
        assert_eq!(write(&r, &record("os-a")).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(write(&r, &record("../x")).is_err());
        let (all, bad) = list(&r).unwrap();
        assert_eq!((all.len(), bad.len()), (1, 0));
        remove(&r, "os-a").unwrap();
        assert!(list(&r).unwrap().0.is_empty());
    }

    #[test]
    fn stale_record_with_no_process_is_recovered_and_cleared() {
        let r = roots();
        write(&r, &record("os-b")).unwrap();
        orphan(&r, "os-b", 2_000_007);
        let swept = sweep(&r).unwrap();
        assert!(!swept.clean(), "observe-only sweep reports, never reclaims");
        assert!(r.jail("os-b").exists(), "sweep changed nothing");
        let rep = recover(&r).unwrap();
        assert_eq!(rep.recovered, ["os-b"], "{rep:?}");
        assert!(rep.clean());
        assert!(
            !r.jail("os-b").exists() && !r.cgroup("os-b").exists() && !r.netns("os-b").exists()
        );
        assert!(!r.claim_base.join("uids/2000007").exists());
        assert!(r.receipts().join("recovered-os-b.json").exists());
        let (records, unreadable) = list(&r).unwrap();
        assert!(records.is_empty(), "record cleared");
        assert!(unreadable.is_empty(), "the receipt is never read as a record: {unreadable:?}");
        assert!(startup_allowed(&r), "the daemon start check passes after recovery");
        assert!(recover(&r).unwrap().clean(), "a second pass is clean, not blocked");
    }

    #[test]
    fn a_live_process_of_the_uid_is_a_refusal_never_a_kill() {
        let r = roots();
        write(&r, &record("os-c")).unwrap();
        orphan(&r, "os-c", 2_000_008);
        process(&r, 4242, 2_000_008);
        let rep = recover(&r).unwrap();
        assert!(rep.recovered.is_empty());
        assert_eq!(rep.unresolved.len(), 1);
        assert!(r.claim_base.join("uids/2000008").exists(), "claim kept while its uid lives");
        assert!(r.proc_root.join("4242").exists());
        assert!(list(&r).unwrap().0.len() == 1, "record kept");
    }

    #[test]
    fn foreign_resources_are_never_adopted_or_touched() {
        let r = roots();
        orphan(&r, "os-foreign", 2_000_009);
        process(&r, 77, 2_000_009);
        let rep = recover(&r).unwrap();
        assert_eq!(rep, RecoveryReport::default(), "no record, nothing observed or reclaimed");
        assert!(r.jail("os-foreign").exists() && r.netns("os-foreign").exists());
        assert!(r.claim_base.join("uids/2000009").exists());
    }

    #[test]
    fn unreadable_records_and_token_mismatch_block() {
        let r = roots();
        write(&r, &record("os-d")).unwrap();
        orphan(&r, "os-d", 2_000_010);
        fs::write(r.records.join("os-junk.json"), b"{not json").unwrap();
        let rep = recover(&r).unwrap();
        assert!(!rep.clean() && rep.recovered.is_empty());
        assert!(r.jail("os-d").exists(), "nothing reclaimed while any record is unreadable");
        fs::remove_file(r.records.join("os-junk.json")).unwrap();
        // Two claims carrying the same token: unknown ownership, refused.
        fs::write(r.claim_base.join("uids/2000011"), "os-d").unwrap();
        let rep = recover(&r).unwrap();
        assert!(rep.recovered.is_empty() && r.jail("os-d").exists());
    }

    #[test]
    fn a_record_with_everything_already_gone_is_cleared() {
        let r = roots();
        let mut rec = record("os-e");
        rec.kind = OwnedKind::Template;
        rec.dirs = vec![r.jail_base.join("templates/.staging-os-e")];
        fs::create_dir_all(&rec.dirs[0]).unwrap();
        write(&r, &rec).unwrap();
        let rep = recover(&r).unwrap();
        assert_eq!(rep.recovered, ["os-e"]);
        assert!(!rec.dirs[0].exists(), "staging removed by its record");
    }

    /// The daemon's restart rule, as `daemon::run` applies it.
    fn startup_allowed(r: &Roots) -> bool {
        let (records, unreadable) = list(r).unwrap();
        records.is_empty() && unreadable.is_empty()
    }

    /// Crash rows of RUST_SNAPSHOTS.md §5: Publishing (outputs in staging, jail and cgroup
    /// present), Stopping (jail already removed, netns and claim left) and a sweeper killed
    /// mid-reclaim (cgroup and jail gone, claim and record left). Each recovers to all-Absent,
    /// clears its record and lets the daemon start.
    #[test]
    fn crash_rows_recover_idempotently_by_record() {
        let r = roots();
        // Publishing.
        let staging = r.jail_base.join("templates/.staging-os-tpl-p");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("template.memory"), [0u8; 16]).unwrap();
        let mut pubrec = record("os-tpl-p");
        pubrec.kind = OwnedKind::Template;
        pubrec.dirs = vec![staging.clone()];
        write(&r, &pubrec).unwrap();
        orphan(&r, "os-tpl-p", 2_000_020);
        // Stopping: the jail went first, the rest remains.
        write(&r, &record("os-s")).unwrap();
        orphan(&r, "os-s", 2_000_021);
        fs::remove_dir_all(r.jail("os-s")).unwrap();
        fs::remove_dir_all(r.cgroup("os-s")).unwrap();
        // Sweeper killed mid-reclaim: only the claim and its marker are left.
        write(&r, &record("os-k")).unwrap();
        orphan(&r, "os-k", 2_000_022);
        fs::remove_dir_all(r.jail("os-k")).unwrap();
        fs::remove_dir_all(r.cgroup("os-k")).unwrap();
        fs::remove_file(r.netns("os-k")).unwrap();
        assert!(!startup_allowed(&r), "a restart refuses while records remain");
        let rep = recover(&r).unwrap();
        assert_eq!(rep.recovered, ["os-k", "os-s", "os-tpl-p"], "{rep:?}");
        assert!(rep.clean());
        assert!(!staging.exists());
        for uid in [2_000_020, 2_000_021, 2_000_022] {
            assert!(!r.claim_base.join(format!("uids/{uid}")).exists());
        }
        assert!(startup_allowed(&r));
    }
}
