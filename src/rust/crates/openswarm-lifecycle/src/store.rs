//! Immutable root history mirrored directly to a read-only Witness directory.

use std::{
    collections::BTreeMap,
    fs::File,
    path::Path,
    sync::{Condvar, Mutex},
};

use anyhow::{bail, Context, Result};
pub use openswarm_sandbox::firecracker::{StartupReadback, ThreadReadback};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    config::Config,
    fs::Directory,
    protocol::{RecipeDigest, RootFact, Status},
};

/// A root-authored immutable observation; Witness never accepts coordinator copies.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub protocol: String,
    pub run: String,
    pub config: RecipeDigest,
    pub sequence: u64,
    pub status: Status,
    pub fact: Option<RootFact>,
    pub startup: Option<StartupReadback>,
}

/// SHA256(domain || NUL || compact serde JSON in the v1 struct field order).
/// Typed deserialization followed by this function supplies the canonical bytes.
pub fn startup_digest(startup: &StartupReadback) -> Result<RecipeDigest> {
    startup.validate_shape()?;
    let encoded = serde_json::to_vec(startup)?;
    if encoded.len() > 96 * 1024 {
        bail!("startup receipt exceeds derived byte budget");
    }
    let mut hash = Sha256::new();
    hash.update(b"openswarm.lifecycle.startup.v1\0");
    hash.update(encoded);
    Ok(RecipeDigest::from_bytes(hash.finalize().into()))
}

pub(crate) trait Store: Send + Sync {
    fn append(
        &self,
        status: &Status,
        fact: Option<RootFact>,
        startup: Option<StartupReadback>,
    ) -> Result<()>;
    fn recovered(&self) -> Vec<Status>;
    fn blocked(&self) -> bool;
    fn facts(&self) -> BTreeMap<crate::protocol::Handle, Vec<RootFact>>;
    /// Publish one start-timing record (`evidence/timings/<name>`): operator measurement, outside
    /// the Witness's `receipts/` and the recoverable state, never read back by the helper.
    fn timing(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let _unused = (name, bytes);
        Ok(())
    }
}

/// Receipts are published in batches (group commit): every concurrent `append` numbers and
/// queues its receipt, one caller at a time commits everything queued, and each caller returns
/// only after its own receipt is durable in both directories. A batch is written under
/// temporary names (state in `state/`, evidence in `staging/`), every file of the batch is
/// fsynced at once (the journal commits them together), the files are renamed into place in
/// sequence order (a crash leaves a temporary name or a contiguous prefix, both of which block
/// the next helper exactly as before), and the three directories are fsynced: one round of
/// file syncs and one of directory syncs per batch instead of six fsyncs per receipt. Only the
/// batch's own files and directories are synced, never the filesystem's other writers (a
/// `syncfs` here waited on guest logs and metrics and made a receipt miss the Witness's 2 s
/// ready window). One failed batch fails every later append.
#[derive(Default)]
struct Commit {
    queue: Vec<Pending>,
    /// Every sequence number below this is durable in both directories.
    durable: u64,
    /// A caller is committing a batch.
    leader: bool,
    failed: Option<String>,
}

struct Pending {
    name: String,
    bytes: Vec<u8>,
}

/// The approved projection of the receipt stream (LIVE_API N1): `public/lifecycle.jsonl`, one
/// line per receipt, `{seq, atMs, participant, role, state, failure, fact}`, the fact without
/// guest text (a `log` fact keeps its byte count only) and never the startup readback. A bounded
/// queue to one thread that owns the pre-created, root-owned file; a full queue drops the line
/// (counted, the first drop logged), so no receipt ever waits on publication.
pub(crate) struct Publisher {
    tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    dropped: std::sync::atomic::AtomicU64,
    participants: BTreeMap<RecipeDigest, String>,
}

/// Lines queued for the publisher past which they are dropped.
const PUBLISH_QUEUE: usize = 4096;

impl Publisher {
    /// Open the pre-created file for append (a regular file owned by root, never a symlink) and
    /// start the writer thread.
    fn open(path: &Path, participants: BTreeMap<RecipeDigest, String>) -> Result<Self> {
        use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .with_context(|| format!("open {}", path.display()))?;
        // registration pre-creates the file root-owned; the helper is root (a test is not)
        let meta = file.metadata()?;
        if !meta.is_file() ||
            !(meta.uid() == 0 || meta.uid() == crate::fs::root_uid()) ||
            meta.nlink() != 1
        {
            bail!("{} is not a root-owned regular file", path.display());
        }
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(PUBLISH_QUEUE);
        let name = path.display().to_string();
        std::thread::Builder::new().name("lifecycle-public".into()).spawn(move || {
            use std::io::Write as _;
            let mut failed = false;
            for line in rx {
                if failed {
                    continue;
                }
                if let Err(e) = file.write_all(&line).and_then(|()| file.flush()) {
                    eprintln!(
                        "openswarm-lifecycle-helper: {name}: {e}; no further lines are written"
                    );
                    failed = true;
                }
            }
        })?;
        Ok(Self { tx, dropped: std::sync::atomic::AtomicU64::new(0), participants })
    }

    /// Queue the line for `receipt`; a full queue drops it.
    fn publish(&self, receipt: &Receipt) {
        let fact = receipt.fact.as_ref().map(|f| match f {
            RootFact::Log { line } => serde_json::json!({"k": "log", "bytes": line.len()}),
            other => serde_json::to_value(other).unwrap_or(serde_json::Value::Null),
        });
        let st = &receipt.status;
        let participant = self.participants.get(&st.recipe).cloned().unwrap_or_else(|| {
            serde_json::to_value(st.role)
                .map_or_else(|_| "?".into(), |v| v.as_str().unwrap_or("?").to_string())
        });
        let line = serde_json::json!({
            "seq": receipt.sequence,
            "atMs": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as i64),
            "participant": participant,
            "role": st.role,
            "state": st.state,
            "failure": st.failure,
            "fact": fact,
        });
        let mut bytes = serde_json::to_vec(&line).unwrap_or_default();
        bytes.push(b'\n');
        if self.tx.try_send(bytes).is_err() &&
            self.dropped.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
        {
            eprintln!("openswarm-lifecycle-helper: public/lifecycle.jsonl queue full: lines dropped (counted)");
        }
    }
}

pub(crate) struct DiskStore {
    state: Directory,
    /// `public/lifecycle.jsonl`, when the registration names one.
    publisher: Option<Publisher>,
    evidence: Directory,
    /// Root-only sibling of `receipts/` where a receipt is written before its no-replace rename
    /// in.
    staging: Directory,
    /// `evidence/timings/`: start-stage measurements (never state, never receipts).
    timings: Directory,
    config: RecipeDigest,
    run: String,
    witness_gid: u32,
    sequence: Mutex<u64>,
    /// Receipts numbered but not yet durable, and the batch committer's state ([`Commit`]).
    commit: Mutex<Commit>,
    committed: Condvar,
    bytes: Mutex<BTreeMap<crate::protocol::Handle, u64>>,
    bytes_per_guest: u64,
    history: Vec<Status>,
    facts: BTreeMap<crate::protocol::Handle, Vec<RootFact>>,
    blocked: bool,
    _lock: File,
}

impl DiskStore {
    pub(crate) fn open(config: &Config) -> Result<Self> {
        let state = Directory::root(&config.state_dir)?;
        let lock = state.lock()?;
        let evidence_parent = Directory::root(&config.evidence_dir)?;
        let evidence = evidence_parent.child("receipts", 0o750, config.witness_gid)?;
        let publisher = match &config.public {
            Some(path) => {
                let participants = config
                    .registered()?
                    .into_iter()
                    .map(|(digest, recipe)| (digest, recipe.participant.clone()))
                    .collect();
                Some(Publisher::open(path, participants)?)
            }
            None => None,
        };
        // Receipts are staged here (root-only, same filesystem) and moved into receipts/ by a
        // no-replace rename, so the Witness, which enumerates receipts/ and refuses foreign names,
        // never observes a temporary file.
        let staging = evidence_parent.child("staging", 0o700, 0)?;
        let timings = evidence_parent.child("timings", 0o750, config.witness_gid)?;
        let digest = config.digest()?;
        let mut entries = Vec::new();
        let mut blocked = false;
        // A staged file left behind is a publication interrupted between its state copy and its
        // evidence copy: unresolved ownership, so the store blocks exactly as a stray state entry
        // does.
        if std::fs::read_dir(staging.path())?.next().is_some() {
            blocked = true;
        }
        for entry in std::fs::read_dir(state.path())? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("invalid state filename"))?;
            if name == "helper.lock" {
                continue;
            }
            // An interrupted publication is unresolved ownership, never an override.
            if !name.starts_with("event-") || !name.ends_with(".json") {
                blocked = true;
                continue;
            }
            entries.push(name);
            if entries.len() > 1_000_000 {
                bail!("retained state count bound exceeded");
            }
        }
        entries.sort();
        let mut last = BTreeMap::new();
        let mut startups = BTreeMap::new();
        let mut facts = BTreeMap::<_, Vec<_>>::new();
        let mut retained_bytes = 0;
        let mut fact_bytes = BTreeMap::new();
        let mut request_handles = BTreeMap::new();
        let mut recipe_handles = BTreeMap::new();
        let mut sequence = 0;
        let mut stored_bytes = BTreeMap::new();
        let bytes_per_guest = config.limits.history_bytes_per_guest()?;
        for name in entries {
            let receipt: Receipt = match state.read_json(&name, 128 * 1024) {
                Ok(value) => value,
                Err(_) => {
                    blocked = true;
                    break;
                }
            };
            if name != format!("event-{sequence:012}.json") ||
                receipt.sequence != sequence ||
                receipt.run != config.run ||
                receipt.config != digest ||
                !receipt_accepted(&receipt)
            {
                blocked = true;
                break;
            }
            let status = &receipt.status;
            let count = stored_bytes.entry(status.handle.clone()).or_insert(0u64);
            *count = count
                .checked_add(serde_json::to_vec(&receipt)?.len() as u64)
                .context("retained byte overflow")?;
            if *count > bytes_per_guest {
                blocked = true;
                break;
            }
            if let Some(startup) = &receipt.startup {
                let digest = match startup_digest(startup) {
                    Ok(digest) => digest,
                    Err(_) => {
                        blocked = true;
                        break;
                    }
                };
                if startups.insert(status.handle.clone(), digest.clone()).is_some() ||
                    status.startup.as_ref() != Some(&digest)
                {
                    blocked = true;
                    break;
                }
            }
            if status.startup.as_ref() != startups.get(&status.handle) ||
                (status.state == crate::protocol::State::Running && status.startup.is_none())
            {
                blocked = true;
                break;
            }
            if let Some(previous) = last.get(&status.handle) {
                let previous: &Status = previous;
                if previous.request_id != status.request_id ||
                    previous.recipe != status.recipe ||
                    previous.role != status.role
                {
                    blocked = true;
                    break;
                }
            }
            if request_handles
                .insert(status.request_id.clone(), status.handle.clone())
                .is_some_and(|old| old != status.handle) ||
                recipe_handles
                    .insert(status.recipe.clone(), status.handle.clone())
                    .is_some_and(|old| old != status.handle) ||
                !config.registered()?.contains_key(&status.recipe) ||
                last.len() > config.limits.guests
            {
                blocked = true;
                break;
            }
            // Both retained copies must exist before prior success is trusted.
            let mirror: Result<Receipt> = evidence.read_json(&name, 128 * 1024);
            if !mirror.is_ok_and(|mirror| {
                serde_json::to_vec(&receipt).ok() == serde_json::to_vec(&mirror).ok()
            }) {
                blocked = true;
            }
            if let Some(fact) = &receipt.fact {
                let values = facts.entry(receipt.status.handle.clone()).or_default();
                let size = serde_json::to_vec(fact)?.len();
                retained_bytes += size;
                let own = fact_bytes.entry(receipt.status.handle.clone()).or_insert(0usize);
                *own += size;
                // One fixed-size host relay fault is reserved independently of guest output.
                if *own > config.limits.fact_bytes_per_guest + crate::protocol::HOST_FAULT_BYTES ||
                    values.len() > config.limits.facts_per_guest ||
                    retained_bytes >
                        config.limits.fact_bytes_total +
                            config.limits.guests * crate::protocol::HOST_FAULT_BYTES
                {
                    blocked = true;
                    break;
                }
                values.push(fact.clone());
            }
            last.insert(receipt.status.handle.clone(), receipt.status);
            sequence += 1;
        }
        Ok(Self {
            state,
            publisher,
            evidence,
            staging,
            timings,
            config: digest,
            run: config.run.clone(),
            witness_gid: config.witness_gid,
            commit: Mutex::new(Commit { durable: sequence, ..Commit::default() }),
            committed: Condvar::new(),
            sequence: Mutex::new(sequence),
            bytes: Mutex::new(stored_bytes),
            bytes_per_guest,
            history: last.into_values().collect(),
            facts,
            blocked,
            _lock: lock,
        })
    }
}

impl Store for DiskStore {
    fn append(
        &self,
        status: &Status,
        fact: Option<RootFact>,
        startup: Option<StartupReadback>,
    ) -> Result<()> {
        if self.blocked {
            bail!("unresolved retained ownership requires M5 recovery; no override");
        }
        let mut sequence =
            self.sequence.lock().map_err(|_| anyhow::anyhow!("history lock poisoned"))?;
        let receipt = Receipt {
            protocol: receipt_protocol(status).into(),
            run: self.run.clone(),
            config: self.config.clone(),
            sequence: *sequence,
            status: status.clone(),
            fact,
            startup,
        };
        let bytes = serde_json::to_vec(&receipt)?;
        if bytes.len() > 128 * 1024 {
            bail!("root receipt exceeds byte bound");
        }
        // the approved projection, queued before the durable write and never waited on
        if let Some(p) = &self.publisher {
            p.publish(&receipt);
        }
        let mut retained =
            self.bytes.lock().map_err(|_| anyhow::anyhow!("history bytes poisoned"))?;
        let count = retained.entry(status.handle.clone()).or_insert(0);
        let next = count.checked_add(bytes.len() as u64).context("history byte overflow")?;
        if next > self.bytes_per_guest {
            bail!("immutable history byte cap reached; cleanup remains independent");
        }
        // Reserve before either write. An interrupted publication never frees this capacity.
        *count = next;
        drop(retained);
        let number = *sequence;
        let name = format!("event-{number:012}.json");
        {
            let mut commit = self.commit.lock().map_err(|_| anyhow::anyhow!("commit poisoned"))?;
            if let Some(failure) = &commit.failed {
                bail!("an earlier receipt batch failed: {failure}");
            }
            // Queued under the sequence lock, so the queue is always in sequence order.
            commit.queue.push(Pending { name, bytes });
        }
        *sequence = sequence.checked_add(1).context("history sequence overflow")?;
        drop(sequence);
        self.wait_durable(number)
    }

    fn recovered(&self) -> Vec<Status> {
        self.history.clone()
    }
    fn blocked(&self) -> bool {
        self.blocked
    }
    fn facts(&self) -> BTreeMap<crate::protocol::Handle, Vec<RootFact>> {
        self.facts.clone()
    }
    fn timing(&self, name: &str, bytes: &[u8]) -> Result<()> {
        if bytes.len() > 16 * 1024 ||
            !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        {
            bail!("timing record name or size out of bounds");
        }
        self.timings.publish(name, bytes, self.witness_gid)
    }
}

impl DiskStore {
    /// Return once receipt `number` is durable, committing queued batches while no other caller
    /// is.
    fn wait_durable(&self, number: u64) -> Result<()> {
        let poisoned = || anyhow::anyhow!("commit poisoned");
        let mut commit = self.commit.lock().map_err(|_| poisoned())?;
        loop {
            if let Some(failure) = &commit.failed {
                bail!("lifecycle receipt batch failed: {failure}");
            }
            if commit.durable > number {
                return Ok(());
            }
            if commit.leader {
                commit = self.committed.wait(commit).map_err(|_| poisoned())?;
                continue;
            }
            commit.leader = true;
            let batch = std::mem::take(&mut commit.queue);
            let first = commit.durable;
            drop(commit);
            let result = self.commit_batch(&batch);
            commit = self.commit.lock().map_err(|_| poisoned())?;
            commit.leader = false;
            match result {
                Ok(()) => commit.durable = first + batch.len() as u64,
                Err(error) => commit.failed = Some(format!("{error:#}")),
            }
            self.committed.notify_all();
        }
    }

    fn commit_batch(&self, batch: &[Pending]) -> Result<()> {
        let mut staged = Vec::with_capacity(batch.len());
        for p in batch {
            staged.push((
                self.state.stage(&p.name, &p.bytes, 0)?,
                self.staging.stage(&p.name, &p.bytes, self.witness_gid)?,
            ));
        }
        let files: Vec<&crate::fs::Staged> = staged.iter().flat_map(|(s, e)| [s, e]).collect();
        all_at_once(&files, |f| f.sync())?;
        for (state, evidence) in &staged {
            self.state.publish_staged(&self.state, state)?;
            self.evidence.publish_staged(&self.staging, evidence)?;
        }
        all_at_once(&[&self.state, &self.staging, &self.evidence], |d| d.sync())
    }
}

/// Run `f` on every item from up to 16 threads at once and return the first error: concurrent
/// fsyncs share journal commits instead of paying one each in turn.
fn all_at_once<T: Sync>(items: &[T], f: impl Fn(&T) -> Result<()> + Sync) -> Result<()> {
    let threads = items.len().clamp(1, 16);
    let chunk = items.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let workers: Vec<_> =
            items.chunks(chunk).map(|part| scope.spawn(|| part.iter().try_for_each(&f))).collect();
        workers.into_iter().try_for_each(|w| {
            w.join().map_err(|_| anyhow::anyhow!("a receipt sync thread panicked"))?
        })
    })
}

#[cfg(test)]
mod publisher_tests {
    use super::*;
    use crate::protocol::{FactsState, Handle, RequestId, Role, State};

    /// One receipt gives one line with the participant resolved from its recipe, the state and
    /// the fact; a `log` fact keeps its byte count only; the startup readback never appears.
    #[test]
    fn a_receipt_publishes_one_sanitized_line() {
        let d = std::env::temp_dir().join(format!(
            "osw-lifecycle-public-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&d).unwrap();
        let path = d.join("lifecycle.jsonl");
        std::fs::write(&path, b"").unwrap();
        let recipe = RecipeDigest::from_bytes([7; 32]);
        let publisher =
            Publisher::open(&path, BTreeMap::from([(recipe.clone(), "local/agent-1".to_string())]))
                .unwrap();
        let status = Status {
            handle: Handle::from_bytes([1; 16]),
            request_id: RequestId::from_bytes([2; 16]),
            recipe,
            role: Role::Agent,
            state: State::Running,
            failure: None,
            facts: FactsState::Streaming,
            readback: None,
            startup: None,
        };
        let receipt = |sequence, fact| Receipt {
            protocol: "openswarm.lifecycle.receipt.v1".into(),
            run: "run-1".into(),
            config: RecipeDigest::from_bytes([3; 32]),
            sequence,
            status: status.clone(),
            fact,
            startup: None,
        };
        publisher.publish(&receipt(4, Some(RootFact::Log { line: "guest text here".into() })));
        publisher.publish(&receipt(
            5,
            Some(RootFact::Probe { name: "agent/no-dns".into(), ok: true, detail: "x".into() }),
        ));
        drop(publisher);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let text = loop {
            let t = std::fs::read_to_string(&path).unwrap();
            if t.lines().count() == 2 || std::time::Instant::now() > deadline {
                break t;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let lines: Vec<serde_json::Value> =
            text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert_eq!(lines[0]["seq"], 4);
        assert_eq!(lines[0]["participant"], "local/agent-1");
        assert_eq!(lines[0]["role"], "agent");
        assert_eq!(lines[0]["state"], "running");
        assert_eq!(lines[0]["fact"], serde_json::json!({"k": "log", "bytes": 15}));
        assert!(lines[0]["atMs"].as_i64().unwrap() > 0);
        assert_eq!(lines[1]["fact"]["k"], "probe");
        assert!(!text.contains("guest text here"));
        assert!(lines[0].get("startup").is_none() && lines[0].get("handle").is_none());
        // a symlink is never the projection
        let link = d.join("link.jsonl");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(Publisher::open(&link, BTreeMap::new()).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::protocol::{FactsState, Handle, RequestId, Role, State};

    #[test]
    #[ignore = "Linux root only, dedicated worker; publication crash state fixtures"]
    fn native_crash_publication_cuts_retain_status_and_close_admission() {
        assert_eq!(crate::fs::root_uid(), 0);
        let base = std::env::var_os("OPENSWARM_NATIVE_TEST_ROOT").expect("dedicated root");
        let base = Directory::root(std::path::Path::new(&base)).unwrap();
        for cut in 0..6 {
            let root = base
                .child(&format!("store-{}-{cut}", hex::encode(rand::random::<[u8; 4]>())), 0o700, 0)
                .unwrap();
            let state = root.child("state", 0o700, 0).unwrap();
            let evidence = root.child("evidence", 0o711, 0).unwrap();
            let mut config = (*crate::server::tests::config()).clone();
            config.state_dir = state.path().into();
            config.evidence_dir = evidence.path().into();
            let store = DiskStore::open(&config).unwrap();
            assert!(DiskStore::open(&config).is_err(), "second helper must not share state lock");
            let status = Status {
                handle: Handle::from_bytes([1; 16]),
                request_id: RequestId::from_bytes([2; 16]),
                recipe: config.public(&config.recipes[0]).unwrap().recipe,
                role: Role::Agent,
                state: State::Registered,
                failure: None,
                facts: FactsState::Pending,
                readback: None,
                startup: None,
            };
            store.append(&status, None, None).unwrap();
            drop(store);
            match cut {
                0 => {
                    std::fs::write(state.path().join(".tmp-empty"), b"").unwrap();
                }
                1 => {
                    std::fs::write(state.path().join(".tmp-partial"), b"{\"protocol\":").unwrap();
                }
                2 => {
                    let file = std::fs::File::create(state.path().join(".tmp-fsynced")).unwrap();
                    file.sync_all().unwrap();
                    std::fs::File::open(state.path()).unwrap().sync_all().unwrap();
                }
                5 => {
                    // Interrupted between the state copy and the evidence copy: the staged file
                    // outlives the crash and must block the next helper like a stray state entry.
                    std::fs::write(evidence.path().join("staging/.tmp-stale"), b"{}").unwrap();
                }
                3 => {
                    std::fs::remove_file(evidence.path().join("receipts/event-000000000000.json"))
                        .unwrap();
                }
                4 => {
                    // state rename completed, Witness publication not yet complete
                    let mut next = status.clone();
                    next.state = State::Starting;
                    let receipt = Receipt {
                        protocol: receipt_protocol(&status).into(),
                        run: config.run.clone(),
                        config: config.digest().unwrap(),
                        sequence: 1,
                        status: next,
                        fact: None,
                        startup: None,
                    };
                    state
                        .publish(
                            "event-000000000001.json",
                            &serde_json::to_vec(&receipt).unwrap(),
                            0,
                        )
                        .unwrap();
                }
                _ => unreachable!(),
            }
            let reopened = DiskStore::open(&config).unwrap();
            assert!(reopened.blocked());
            assert_eq!(reopened.recovered().len(), 1);
            assert_eq!(reopened.recovered()[0].handle, status.handle);
            assert!(
                reopened.append(&status, None, None).is_err(),
                "no operator override before recovery"
            );
            drop(reopened);
            std::fs::remove_dir_all(root.path()).unwrap();
        }
    }
    /// Concurrent appends commit in batches: every receipt is durable and contiguous in both
    /// directories, byte-identical, and a reopened store recovers all of them unblocked.
    #[test]
    #[ignore = "Linux root only, dedicated worker; receipt group commit"]
    fn native_concurrent_appends_commit_in_batches_and_recover() {
        assert_eq!(crate::fs::root_uid(), 0);
        let base = std::env::var_os("OPENSWARM_NATIVE_TEST_ROOT").expect("dedicated root");
        let base = Directory::root(std::path::Path::new(&base)).unwrap();
        let root = base
            .child(&format!("batch-{}", hex::encode(rand::random::<[u8; 4]>())), 0o700, 0)
            .unwrap();
        let state = root.child("state", 0o700, 0).unwrap();
        let evidence = root.child("evidence", 0o711, 0).unwrap();
        let mut config = (*crate::server::tests::config()).clone();
        config.state_dir = state.path().into();
        config.evidence_dir = evidence.path().into();
        let store = std::sync::Arc::new(DiskStore::open(&config).unwrap());
        let recipe = config.public(&config.recipes[0]).unwrap().recipe;
        let (threads, each) = (64u8, 12usize);
        let started = std::time::Instant::now();
        std::thread::scope(|scope| {
            for _ in 0..threads {
                let (store, recipe) = (store.clone(), recipe.clone());
                scope.spawn(move || {
                    let status = Status {
                        // one guest (the registration's one recipe), appended from every thread
                        handle: Handle::from_bytes([1; 16]),
                        request_id: RequestId::from_bytes([2; 16]),
                        recipe,
                        role: Role::Agent,
                        state: State::Registered,
                        failure: None,
                        facts: FactsState::Pending,
                        readback: None,
                        startup: None,
                    };
                    for _ in 0..each {
                        store.append(&status, None, None).unwrap();
                    }
                });
            }
        });
        let total = threads as usize * each;
        eprintln!(
            "{total} receipts from {threads} threads in {:?} (group commit)",
            started.elapsed()
        );
        drop(store);
        for n in 0..total {
            let name = format!("event-{n:012}.json");
            let a = std::fs::read(state.path().join(&name)).unwrap();
            let b = std::fs::read(evidence.path().join("receipts").join(&name)).unwrap();
            assert_eq!(a, b, "{name} differs between state and evidence");
        }
        assert_eq!(std::fs::read_dir(evidence.path().join("staging")).unwrap().count(), 0);
        let reopened = DiskStore::open(&config).unwrap();
        assert!(!reopened.blocked());
        assert_eq!(reopened.recovered().len(), 1);
        drop(reopened);
        std::fs::remove_dir_all(root.path()).unwrap();
    }
}

fn wire_name<T: serde::Serialize>(value: &T) -> Option<String> {
    serde_json::to_value(value).ok()?.as_str().map(str::to_owned)
}

/// v1 unless the status carries a v2-only `Role`/`State` (`docs/RUST_SNAPSHOTS.md` §6), so a
/// cold run's receipts stay byte-identical to v1.
fn receipt_protocol(status: &Status) -> &'static str {
    let (Some(role), Some(state)) = (wire_name(&status.role), wire_name(&status.state)) else {
        return crate::templates::RECEIPT_V2;
    };
    match crate::templates::accept_receipt(crate::templates::RECEIPT_V1, &role, &state) {
        Ok(_) => crate::templates::RECEIPT_V1,
        Err(_) => crate::templates::RECEIPT_V2,
    }
}

/// The restart reader accepts exactly v1 and v2; a v1 receipt only with v1 values.
fn receipt_accepted(receipt: &Receipt) -> bool {
    let (Some(role), Some(state)) =
        (wire_name(&receipt.status.role), wire_name(&receipt.status.state))
    else {
        return false;
    };
    crate::templates::accept_receipt(&receipt.protocol, &role, &state).is_ok()
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    #[test]
    fn startup_digest_is_domain_bound_and_maximum_profile_fits_receipt() {
        let mut profile = crate::server::tests::startup_fixture();
        let original = startup_digest(&profile).unwrap();
        profile.root_inode += 1;
        assert_ne!(startup_digest(&profile).unwrap(), original);
        let thread = profile.threads[0].clone();
        profile.threads = (0..openswarm_sandbox::firecracker::MAX_THREADS)
            .map(|i| {
                let mut value = thread.clone();
                value.tid = if i == 0 { profile.admitted.vmm.pid } else { 1000 + i as u32 };
                value
            })
            .collect();
        let digest = startup_digest(&profile).unwrap();
        let receipt = Receipt {
            protocol: "openswarm.lifecycle.receipt.v1".into(),
            run: "x".repeat(64),
            config: RecipeDigest::from_bytes([1; 32]),
            sequence: u64::MAX,
            status: Status {
                handle: crate::protocol::Handle::from_bytes([2; 16]),
                request_id: crate::protocol::RequestId::from_bytes([3; 16]),
                recipe: RecipeDigest::from_bytes([4; 32]),
                role: crate::protocol::Role::Agent,
                state: crate::protocol::State::Running,
                failure: None,
                facts: crate::protocol::FactsState::Pending,
                readback: None,
                startup: Some(digest),
            },
            fact: None,
            startup: Some(profile.clone()),
        };
        assert!(serde_json::to_vec(&receipt).unwrap().len() < 96 * 1024);
        profile.threads.push(thread);
        assert!(startup_digest(&profile).is_err());
        profile.threads.clear();
        assert!(startup_digest(&profile).is_err());
    }
}
