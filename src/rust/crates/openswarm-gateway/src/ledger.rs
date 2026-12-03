//! The ledger actor (docs/RUST_ACCOUNTING.md): one OS thread owns the run's journal, lock, report
//! (`spend.jsonl`) and books; the async side sends it admissions, responses, settlements and
//! refusals over a bounded channel and awaits replies that come only after the records are on disk.
//! Nothing is acknowledged or forwarded before its sync; admissions share one authoritative
//! rate-limit window; a storage failure stops admission for the rest of the process; the run closes
//! with a `seal` bound to the journal's digest and the reconciled report. No `f64` lives here. When
//! bodies are recorded, a sibling writer thread owns `bodies.jsonl` (crate::bodies): append-only,
//! flushed per line, synced before the seal, bounded. It is a debugging record, not accounting: a
//! bodies problem (its bound, a failed write, a queue full past the settle wait) stops recording
//! for the rest of the run and never fails the ledger, admission, settlement or the seal. On a
//! native host the same thread also appends every line it wrote to the registration's
//! `public/bodies.jsonl` ([`Config::public_bodies`]), so the copy is byte for byte the private
//! file; the private file stays the record.
#![deny(unused_must_use)]
#![deny(clippy::let_underscore_must_use)]

use std::{
    ffi::OsStr,
    fs::File,
    io::{Read as _, Seek as _, Write as _},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender, TrySendError},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use openswarm_proto::Spend;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, oneshot};

use crate::{
    books::Refusal,
    journal::{
        reconcile_spend, sha256_hex, BlockWhy, CallState, LedgerError, Outcome, Owner, Policy,
        Record, Recovered, Replay, Stage, Summary, BINARY, DETAIL, FORMAT, JOURNAL, LOCK, SPEND,
        SUMMARY,
    },
    safeopen::{self, DirRule, FileRule, Owner as FileOwner},
    sys,
};

pub use crate::journal::{finalized, from_status, verify, verify_run, SpendCheck};

/// The writer queue: a full queue refuses the admission at once.
const QUEUE: usize = 4096;
/// Records per batch at most.
const BATCH: usize = 512;
/// How long a settle waits for a queue slot before failing the ledger.
const SETTLE_WAIT: Duration = Duration::from_secs(30);
/// Lines queued for the `bodies.jsonl` writer: each is at most a few times `2 × bodies::MAX_SIDE`,
/// so this bounds the memory held for it. A full queue makes the settling call wait (bounded by
/// [`SETTLE_WAIT`]), never drop.
const BODIES_QUEUE: usize = 64;
/// `bodies.jsonl`'s default bound (`gateway.json` `ledger.max_bodies_bytes`).
pub const DEFAULT_MAX_BODIES_BYTES: u64 = 256 << 20;
pub use crate::journal::MAX_SUMMARY_BYTES;

/// The run-level bounds (`gateway.json` `ledger`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub max_calls: u64,
    pub max_bytes: u64,
    /// `spend.jsonl`'s bound, refusal lines included.
    pub max_spend_bytes: u64,
    /// `bodies.jsonl`'s bound, when bodies are recorded.
    pub max_bodies_bytes: u64,
    pub max_record_bytes: u32,
    pub filesystems: Vec<String>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_calls: 100_000,
            max_bytes: 192 << 20,
            max_spend_bytes: 48 << 20,
            max_bodies_bytes: DEFAULT_MAX_BODIES_BYTES,
            max_record_bytes: crate::journal::DEFAULT_MAX_RECORD_BYTES,
            filesystems: default_filesystems(),
        }
    }
}

pub fn default_filesystems() -> Vec<String> {
    ["ext4", "xfs", "btrfs", "apfs", "overlay"].iter().map(|s| s.to_string()).collect()
}

/// What opens a ledger.
#[derive(Debug, Clone)]
pub struct Config {
    pub run: String,
    pub policy: Policy,
    /// `dev` or `native`: the secrets policy in force, recorded in the header.
    pub secrets: String,
    pub limits: Limits,
    /// Open `bodies.jsonl` and accept [`Ledger::record_body`] lines.
    pub record_bodies: bool,
    /// The native host's pre-created `public/bodies.jsonl` (LIVE_API N4): with `record_bodies`,
    /// every line written to `bodies.jsonl` (the stop line included) is appended here too, by the
    /// same writer thread, right after it. Never created here; a copy that cannot be opened, is
    /// not the private file's length at open, or fails a write is no longer published (logged
    /// once) and recording goes on: the private file is the record.
    pub public_bodies: Option<PathBuf>,
}

/// Where an in-process "crash" is simulated: after the first synced batch holding a record of this
/// kind the actor closes its files and answers nothing more, as a killed process would. Tests only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashPoint {
    /// After the admit batch is synced, before its reply: the guest is never answered, nothing is
    /// forwarded.
    AdmitSynced,
    /// After the admit batch is synced and replied: the call is forwarded, then nothing more
    /// lands.
    Forwarded,
    /// After the batch holding a `response` record.
    Response,
    /// After the batch holding a `settle` record.
    Settle,
}

/// Fault injection for tests. The default injects nothing.
#[derive(Debug, Clone, Default)]
pub struct Faults {
    /// The Nth append (1-based) fails with an I/O error.
    pub fail_append_at: Option<u64>,
    /// The Nth append writes half its bytes, then fails.
    pub partial_append_at: Option<u64>,
    /// The Nth sync fails.
    pub fail_sync_at: Option<u64>,
    /// Added to every sync.
    pub sync_delay: Duration,
    /// While set, the actor sleeps before each batch (fills the queue).
    pub stall: Option<Arc<AtomicBool>>,
    /// Set by the actor while it waits in the stall loop, holding the batch it took: a test waits
    /// for it before filling the queue, so the fill never races the actor's next receive.
    pub stalled: Option<Arc<AtomicBool>>,
    /// The actor thread exits before the Nth batch.
    pub die_at: Option<u64>,
    pub crash_after: Option<CrashPoint>,
    /// The seal's sync fails (the run has no durable closure).
    pub fail_seal_sync: bool,
    /// Replaces [`MAX_SUMMARY_BYTES`] (tests reach the summary bound without a huge run).
    pub summary_bound: Option<u64>,
    /// Replaces the gateway's service-shutdown drain wait (tests reach it without waiting a
    /// minute).
    pub shutdown_wait: Option<std::time::Duration>,
    /// Replaces the gateway's [`crate::server::CALLS_FLUSH_WAIT`] before the seal.
    pub calls_flush_wait: Option<std::time::Duration>,
}

/// An admission the actor accepted and made durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Admitted {
    pub call: u64,
    pub at_ms: i64,
}

/// Why an admission did not happen.
#[derive(Debug)]
pub enum AdmitError {
    /// A cap or window; not a ledger fault.
    Refused(Refusal),
    Ledger(LedgerError),
}

/// The request for one admission.
#[derive(Debug, Clone)]
pub struct AdmitRequest {
    pub agent: String,
    pub request: String,
    pub route: String,
    pub model: String,
    pub tokens: u64,
    pub est_in: u64,
    pub max_out: u64,
    /// Mock mode: settle at once with this synthetic usage, no dispatch.
    pub mock: Option<(u64, u64)>,
}

/// One settlement.
#[derive(Debug, Clone)]
pub struct SettleRequest {
    pub call: u64,
    pub outcome: Outcome,
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    pub status: u16,
    pub ms: u64,
    /// An [`Outcome::UpstreamError`]'s error type ([`crate::journal::valid_error_type`]); `None`
    /// for every other outcome.
    pub error: Option<String>,
}

enum Msg {
    Admit {
        req: AdmitRequest,
        reply: oneshot::Sender<Result<Admitted, AdmitError>>,
    },
    Response {
        call: u64,
        status: u16,
    },
    Settle {
        req: SettleRequest,
        reply: Option<oneshot::Sender<Result<(), LedgerError>>>,
    },
    /// A refusal line for the report (never forwarded, never journaled).
    Report(Spend),
    WriteSummary {
        reply: oneshot::Sender<Result<Summary, LedgerError>>,
    },
    Seal {
        reply: oneshot::Sender<Result<Summary, LedgerError>>,
    },
    Stop {
        reply: oneshot::Sender<()>,
    },
}

/// What every side reads without asking the actor.
struct Shared {
    snapshot: Mutex<Snapshot>,
    stopped: AtomicBool,
    failed: Mutex<Option<String>>,
    storage_failures: AtomicU64,
    /// Refusal lines not written because the run was already sealed (the seal binds the report's
    /// bytes).
    refused_after_seal: AtomicU64,
    booked: broadcast::Sender<Spend>,
    /// Why `bodies.jsonl` recording stopped (`cap`, `write-error`, `queue-full`); once set, for
    /// good.
    bodies_stopped: Mutex<Option<&'static str>>,
}

#[derive(Debug, Clone)]
struct Snapshot {
    totals: Value,
    summary: Summary,
}

/// The handle. Cloning shares the actor.
#[derive(Clone)]
pub struct Ledger {
    tx: SyncSender<Msg>,
    /// The `bodies.jsonl` writer, when bodies are recorded.
    bodies: Option<SyncSender<BodiesMsg>>,
    shared: Arc<Shared>,
    dir_path: PathBuf,
    max_record: u64,
}

/// A ledger just opened, with what recovery did.
pub struct Opened {
    pub ledger: Ledger,
    pub recovered: Vec<(u64, CallState)>,
    pub fstype: String,
    pub new_journal: bool,
    /// Report lines written at open for settled calls that lacked one.
    pub backfilled: u64,
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn owner() -> Owner {
    Owner { pid: std::process::id(), uid: sys::euid(), host: sys::hostname() }
}

impl Ledger {
    /// Open or create the run's ledger in `dir`: lock, filesystem and safe-open checks, replay,
    /// policy check, the report reconciled line by line, recovery (every open call marked
    /// `uncertain` and blocked), then serve.
    pub fn open(dir: &Path, cfg: Config, faults: Faults) -> Result<Opened, LedgerError> {
        let me = sys::euid();
        let unsafe_err = |u: safeopen::Unsafe| LedgerError::UnsafePath { path: u.path, why: u.why };
        let dirfd =
            safeopen::walk(dir, DirRule { owner: FileOwner::RootOrUid(me), allow_sticky: true })
                .map_err(unsafe_err)?;
        let m = dirfd.metadata().map_err(|e| LedgerError::Io {
            path: dir.into(),
            op: "stat",
            source: e,
        })?;
        {
            use std::os::unix::fs::MetadataExt as _;
            if m.uid() != me {
                return Err(LedgerError::UnsafePath {
                    path: dir.into(),
                    why: format!("owned by uid {}, not the gateway", m.uid()),
                });
            }
        }
        let fstype = sys::fstatfs_name(&dirfd).map_err(|e| LedgerError::Io {
            path: dir.into(),
            op: "statfs",
            source: e,
        })?;
        if !cfg.limits.filesystems.iter().any(|f| f.eq_ignore_ascii_case(&fstype)) {
            return Err(LedgerError::UnsupportedFs { fstype });
        }
        let io = |name: &str, op: &'static str, e: std::io::Error| LedgerError::Io {
            path: dir.join(name),
            op,
            source: e,
        };
        let strict = FileRule {
            owner: FileOwner::Uid(me),
            gid: None,
            exact_mode: None,
            no_group_other: true,
            max_size: crate::journal::MAX_JOURNAL_READ,
        };
        // The lock: created if absent, held exclusively for the process lifetime.
        let lock = safeopen::open_in(&dirfd, OsStr::new(LOCK), libc::O_RDWR | libc::O_CREAT, 0o600)
            .map_err(|e| io(LOCK, "open", e))?;
        let lock_id = safeopen::check_file(&lock, &dir.join(LOCK), strict).map_err(unsafe_err)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                let mut held = String::new();
                let mut l = &lock;
                if l.read_to_string(&mut held).is_err() {
                    held.clear();
                }
                return Err(LedgerError::Owned {
                    path: dir.join(LOCK),
                    owner: held.trim().to_string(),
                });
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(io(LOCK, "lock", e)),
        }
        {
            let mut l = &lock;
            let who = owner();
            let who = format!("{} pid {}\n", who.host, who.pid);
            l.set_len(0).map_err(|e| io(LOCK, "write", e))?;
            l.write_all(who.as_bytes()).map_err(|e| io(LOCK, "write", e))?;
        }
        // The journal: created `0600` with O_EXCL, else reopened for append; never followed.
        let (journal, new_journal) = match safeopen::open_in(
            &dirfd,
            OsStr::new(JOURNAL),
            libc::O_RDWR | libc::O_APPEND | libc::O_CREAT | libc::O_EXCL,
            0o600,
        ) {
            Ok(f) => (f, true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (
                safeopen::open_in(&dirfd, OsStr::new(JOURNAL), libc::O_RDWR | libc::O_APPEND, 0)
                    .map_err(|e| io(JOURNAL, "open", e))?,
                false,
            ),
            Err(e) => return Err(io(JOURNAL, "create", e)),
        };
        let journal_id =
            safeopen::check_file(&journal, &dir.join(JOURNAL), strict).map_err(unsafe_err)?;
        // The report: created `0600` when absent; an existing one keeps its mode (it holds no
        // secret).
        let spend = safeopen::open_in(
            &dirfd,
            OsStr::new(SPEND),
            libc::O_RDWR | libc::O_APPEND | libc::O_CREAT,
            0o600,
        )
        .map_err(|e| io(SPEND, "open", e))?;
        safeopen::check_file(
            &spend,
            &dir.join(SPEND),
            FileRule { no_group_other: false, ..strict },
        )
        .map_err(unsafe_err)?;
        // The bodies file: append-only, created `0600`, never followed. A file that cannot be
        // opened safely means no bodies for this process (logged), never a refused ledger.
        let bodies = if cfg.record_bodies {
            let name = crate::bodies::BODIES;
            let opened = safeopen::open_in(
                &dirfd,
                OsStr::new(name),
                libc::O_RDWR | libc::O_APPEND | libc::O_CREAT,
                0o600,
            )
            .map_err(|e| e.to_string())
            .and_then(|f| {
                let rule = FileRule { no_group_other: false, max_size: u64::MAX, ..strict };
                safeopen::check_file(&f, &dir.join(name), rule).map_err(|u| u.why)?;
                repair_tail(&f).map(|(len, stopped)| (f, len, stopped)).map_err(|e| e.to_string())
            });
            match opened {
                Ok((f, len, stopped)) => {
                    let public = cfg.public_bodies.as_deref().and_then(|p| public_copy(p, &f, len));
                    Some((f, len, stopped, public))
                }
                Err(why) => {
                    tracing::warn!(why = %why, "bodies.jsonl not opened: no call bodies are recorded");
                    None
                }
            }
        } else {
            None
        };
        if new_journal {
            dirfd.sync_all().map_err(|e| LedgerError::Io {
                path: dir.into(),
                op: "sync",
                source: e,
            })?;
        }
        let max_record = u64::from(cfg.limits.max_record_bytes);
        let max_bodies_bytes = cfg.limits.max_bodies_bytes;
        let policy_hash = cfg.policy.hash();
        let mut hasher = Sha256::new();
        let (mut replay, records): (Replay, Vec<Record>) = if new_journal {
            let header = Record::Header {
                seq: 0,
                format: FORMAT,
                binary: BINARY.into(),
                run: cfg.run.clone(),
                policy: policy_hash,
                secrets: cfg.secrets.clone(),
                fstype: fstype.clone(),
                caps: cfg.policy.caps,
                at_ms: now_ms(),
                owner: owner(),
            };
            let mut r = crate::journal::replay(&header.encode(), max_record)?;
            // Nothing is on disk yet: the first batch (header included) is what the byte count
            // starts from.
            r.bytes = 0;
            let open = Record::Open {
                seq: 1,
                at_ms: now_ms(),
                binary: BINARY.into(),
                owner: owner(),
                recovered: Recovered::default(),
            };
            (r, vec![header, open])
        } else {
            // An oversized journal (a lowered `max_bytes`) is refused before it is read or
            // recovered.
            let on_disk = journal.metadata().map_err(|e| io(JOURNAL, "stat", e))?.len();
            if on_disk > cfg.limits.max_bytes {
                return Err(LedgerError::Full { which: "bytes", limit: cfg.limits.max_bytes });
            }
            let mut bytes = Vec::new();
            let j = &journal;
            j.take(crate::journal::MAX_JOURNAL_READ + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| io(JOURNAL, "read", e))?;
            if bytes.len() as u64 > crate::journal::MAX_JOURNAL_READ {
                return Err(LedgerError::UnsafePath {
                    path: dir.join(JOURNAL),
                    why: "over the read bound".into(),
                });
            }
            let r = crate::journal::replay(&bytes, max_record)?;
            hasher.update(&bytes);
            if r.header.run != cfg.run {
                return Err(LedgerError::RunMismatch { journal: r.header.run, given: cfg.run });
            }
            if r.header.policy != policy_hash {
                // The header holds only the hash; the caps it carries let us name one group at
                // least.
                let group = if r.header.caps != cfg.policy.caps {
                    "caps"
                } else {
                    "policy (models, bounds)"
                };
                return Err(LedgerError::PolicyMismatch { group });
            }
            let open_calls: Vec<(u64, CallState)> =
                r.open_calls().map(|(c, s)| (c, s.clone())).collect();
            let mut seq = r.last_seq;
            let mut records = Vec::new();
            seq += 1;
            records.push(Record::Open {
                seq,
                at_ms: now_ms(),
                binary: BINARY.into(),
                owner: owner(),
                recovered: Recovered { uncertain: open_calls.len() as u64 },
            });
            for (call, c) in &open_calls {
                seq += 1;
                records.push(Record::Settle {
                    seq,
                    call: *call,
                    outcome: Outcome::Uncertain,
                    input: c.est_in,
                    output: c.max_out,
                    cached: 0,
                    status: 0,
                    ms: 0,
                    error: None,
                });
                seq += 1;
                records.push(Record::Block {
                    seq,
                    why: BlockWhy::Uncertain,
                    call: *call,
                    at_ms: now_ms(),
                });
            }
            (r, records)
        };
        // The report as it is: every line parses and agrees with the journal, or the open refuses.
        // Its size is taken from the descriptor and bounded before it is read.
        let spend_len = spend.metadata().map_err(|e| io(SPEND, "stat", e))?.len();
        if spend_len > cfg.limits.max_spend_bytes {
            return Err(LedgerError::Full {
                which: "spend bytes",
                limit: cfg.limits.max_spend_bytes,
            });
        }
        let spend_bytes = read_whole(&spend, dir.join(SPEND))?;
        if spend_bytes.len() as u64 != spend_len {
            return Err(LedgerError::UnsafePath {
                path: dir.join(SPEND),
                why: "changed size while read".into(),
            });
        }
        let present = reconcile_spend(&replay, &spend_bytes, &dir.join(SPEND))?.calls;
        // Everything about to be written is applied to the projection first (the header already
        // made it); the first synced batch below either lands them all or fails the open.
        let recovered: Vec<(u64, CallState)> = if new_journal {
            Vec::new()
        } else {
            replay.open_calls().map(|(c, s)| (c, s.clone())).collect()
        };
        for rec in records.iter().filter(|r| !matches!(r, Record::Header { .. })) {
            replay.apply(rec, 0, 0)?;
        }
        let (booked, _) = broadcast::channel(1024);
        let shared = Arc::new(Shared {
            snapshot: Mutex::new(Snapshot {
                totals: replay.books.totals(),
                summary: replay.summary(0, None),
            }),
            stopped: AtomicBool::new(false),
            failed: Mutex::new(None),
            storage_failures: AtomicU64::new(0),
            refused_after_seal: AtomicU64::new(0),
            bodies_stopped: Mutex::new(None),
            booked,
        });
        let mut actor = Actor {
            dir: dirfd,
            dir_path: dir.to_path_buf(),
            lock,
            lock_id: (lock_id.dev, lock_id.ino),
            journal,
            journal_id: (journal_id.dev, journal_id.ino),
            spend,
            spend_len,
            replay,
            hasher,
            limits: cfg.limits,
            faults,
            shared: shared.clone(),
            appends: 0,
            syncs: 0,
            batches: 0,
            crashed: false,
            retained: None,
            sealed_spend: None,
        };
        // Recovery (or the header) is the first synced batch; before it nothing is served.
        actor.append_records(&records)?;
        // Report lines for settled calls that have none (a kill between settle and its line, or
        // recovery).
        let missing: Vec<(u64, CallState)> = actor
            .replay
            .settled_calls()
            .filter(|(c, _)| !present.contains_key(c))
            .map(|(c, s)| (c, s.clone()))
            .collect();
        let backfilled = missing.len() as u64;
        for (call, c) in &missing {
            if let Some(line) = c.spend_line(*call) {
                actor.report(&line)?;
            }
        }
        actor.publish(None);
        let (tx, rx) = sync_channel::<Msg>(QUEUE);
        let shared_for_thread = shared.clone();
        std::thread::Builder::new()
            .name("ledger".into())
            .spawn(move || actor.run(rx, shared_for_thread))
            .map_err(|e| LedgerError::Io { path: dir.into(), op: "spawn", source: e })?;
        let bodies = match bodies {
            Some((f, len, stopped, public)) => {
                if stopped.is_some() || len > max_bodies_bytes {
                    // Stopped by an earlier process (its last line says why), or over a lowered
                    // bound: stays stopped.
                    let why = stopped.unwrap_or("cap");
                    *shared.bodies_stopped.lock().unwrap_or_else(|e| e.into_inner()) = Some(why);
                }
                let marked = stopped.is_some();
                Some(
                    BodiesWriter::start(f, public, len, max_bodies_bytes, marked, shared.clone())
                        .map_err(|e| LedgerError::Io { path: dir.into(), op: "spawn", source: e })?,
                )
            }
            None => None,
        };
        let ledger = Ledger { tx, bodies, shared, dir_path: dir.to_path_buf(), max_record };
        Ok(Opened { ledger, recovered, fstype, new_journal, backfilled })
    }

    /// Every line written to `spend.jsonl`, as it is written.
    pub fn subscribe(&self) -> broadcast::Receiver<Spend> {
        self.shared.booked.subscribe()
    }

    fn failed(&self) -> Option<LedgerError> {
        self.shared
            .failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .map(|reason| LedgerError::Failed { reason })
    }

    fn fail(&self, reason: &str) {
        fail(&self.shared, reason);
    }

    /// Reserve and dispatch (or reserve and settle, in mock mode), durably, before answering.
    pub async fn admit(&self, req: AdmitRequest) -> Result<Admitted, AdmitError> {
        if let Some(e) = self.failed() {
            return Err(AdmitError::Ledger(e));
        }
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err(AdmitError::Ledger(LedgerError::Stopped));
        }
        let (reply, rx) = oneshot::channel();
        match self.tx.try_send(Msg::Admit { req, reply }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Err(AdmitError::Ledger(LedgerError::Busy)),
            Err(TrySendError::Disconnected(_)) => {
                self.fail("writer_died");
                return Err(AdmitError::Ledger(LedgerError::Failed {
                    reason: "writer_died".into(),
                }));
            }
        }
        match rx.await {
            Ok(r) => r,
            Err(_) => Err(AdmitError::Ledger(
                self.failed().unwrap_or(LedgerError::Failed { reason: "crashed".into() }),
            )),
        }
    }

    /// Note the upstream's response head. Rides the next sync; a refused transition is logged by
    /// the actor. Returns whether the record was queued (a full queue drops it: the settle
    /// still comes and carries the charge).
    pub fn response(&self, call: u64, status: u16) -> bool {
        match self.tx.try_send(Msg::Response { call, status }) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                tracing::warn!(
                    call,
                    "ledger queue full; response record dropped (settle still comes)"
                );
                false
            }
            Err(TrySendError::Disconnected(_)) => {
                self.fail("writer_died");
                false
            }
        }
    }

    /// Settle a call, durably. Waits for a queue slot (bounded); a dead writer fails the ledger.
    pub async fn settle(&self, req: SettleRequest) -> Result<(), LedgerError> {
        let (reply, rx) = oneshot::channel();
        let msg = Msg::Settle { req, reply: Some(reply) };
        self.send_waiting(msg).await?;
        match rx.await {
            Ok(r) => r,
            Err(_) => {
                Err(self.failed().unwrap_or(LedgerError::Failed { reason: "crashed".into() }))
            }
        }
    }

    async fn send_waiting(&self, mut msg: Msg) -> Result<(), LedgerError> {
        let deadline = tokio::time::Instant::now() + SETTLE_WAIT;
        loop {
            match self.tx.try_send(msg) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Full(m)) => {
                    if tokio::time::Instant::now() >= deadline {
                        self.fail("settle_queue_full");
                        return Err(LedgerError::Failed { reason: "settle_queue_full".into() });
                    }
                    msg = m;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Err(TrySendError::Disconnected(_)) => {
                    self.fail("writer_died");
                    return Err(LedgerError::Failed { reason: "writer_died".into() });
                }
            }
        }
    }

    /// The backstop for a call dropped unsettled: a `reservation` settle, enqueued without waiting.
    /// A failed enqueue fails the ledger and leaves the call open for the next owner.
    pub fn settle_backstop(&self, req: SettleRequest) {
        let call = req.call;
        match self.tx.try_send(Msg::Settle { req, reply: None }) {
            Ok(()) => {
                tracing::warn!(
                    call,
                    "call dropped unsettled; settled at its reservation by the backstop"
                )
            }
            Err(TrySendError::Full(_)) => self.fail("backstop_full"),
            Err(TrySendError::Disconnected(_)) => self.fail("writer_died"),
        }
    }

    /// A refusal line for the report (nothing was reserved). Dropped with a warning when the queue
    /// is full: the report of a refusal is not accounting.
    pub fn report(&self, line: Spend) {
        if let Err(TrySendError::Full(_)) = self.tx.try_send(Msg::Report(line)) {
            tracing::warn!("ledger queue full; a refusal line was not reported");
        }
    }

    /// Whether `bodies.jsonl` is being written.
    pub fn records_bodies(&self) -> bool {
        self.bodies.is_some()
    }

    /// Why recording call bodies stopped, if it did (`cap`, `write-error`, `queue-full`).
    pub fn bodies_stopped(&self) -> Option<&'static str> {
        *self.shared.bodies_stopped.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queue one encoded `bodies.jsonl` line (crate::bodies) for the writer thread. Waits for a
    /// queue slot, at most the settle wait; past it recording stops (`queue-full`). Never fails
    /// anything: once stopped, or without bodies recording, the line is dropped.
    pub async fn record_body(&self, line: Vec<u8>) {
        let Some(tx) = &self.bodies else { return };
        if self.bodies_stopped().is_some() {
            return;
        }
        let deadline = tokio::time::Instant::now() + SETTLE_WAIT;
        let mut msg = BodiesMsg::Line(line);
        loop {
            match tx.try_send(msg) {
                Ok(()) => return,
                Err(TrySendError::Full(m)) if tokio::time::Instant::now() < deadline => {
                    msg = m;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Err(TrySendError::Full(_)) => return stop_bodies(&self.shared, "queue-full"),
                Err(TrySendError::Disconnected(_)) => {
                    return stop_bodies(&self.shared, "write-error")
                }
            }
        }
    }

    /// Wait (bounded by the settle wait) until every `bodies.jsonl` line queued so far is written
    /// and the file synced. Without bodies recording it returns at once; a problem stops
    /// recording, never fails anything.
    pub async fn flush_bodies(&self) {
        let Some(tx) = &self.bodies else { return };
        let (ack, done) = oneshot::channel();
        let deadline = tokio::time::Instant::now() + SETTLE_WAIT;
        let mut msg = BodiesMsg::Flush(ack);
        loop {
            match tx.try_send(msg) {
                Ok(()) => break,
                Err(TrySendError::Full(m)) if tokio::time::Instant::now() < deadline => {
                    msg = m;
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                Err(TrySendError::Full(_)) => return stop_bodies(&self.shared, "queue-full"),
                Err(TrySendError::Disconnected(_)) => {
                    return stop_bodies(&self.shared, "write-error")
                }
            }
        }
        if tokio::time::timeout_at(deadline, done).await.is_err() {
            stop_bodies(&self.shared, "queue-full");
        }
    }

    /// Stop admitting; in-flight calls still settle. Irreversible for this process.
    pub fn stop_admission(&self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
    }

    pub fn admission_stopped(&self) -> bool {
        self.shared.stopped.load(Ordering::SeqCst)
    }

    /// Refusals after the seal: answered, counted here, not written (the sealed report stays as
    /// sealed).
    pub fn refused_after_seal(&self) -> u64 {
        self.shared.refused_after_seal.load(Ordering::SeqCst)
    }

    /// The failure that stopped the ledger, if any.
    pub fn failure(&self) -> Option<String> {
        self.shared.failed.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Per-agent totals, as of the last synced batch.
    pub fn totals(&self) -> Value {
        self.shared.snapshot.lock().unwrap_or_else(|e| e.into_inner()).totals.clone()
    }

    /// The summary, as of the last synced batch, with this process's storage failures.
    pub fn summary(&self) -> Summary {
        let mut s = self.shared.snapshot.lock().unwrap_or_else(|e| e.into_inner()).summary.clone();
        let live = self.shared.storage_failures.load(Ordering::SeqCst);
        s.storage_failures = s.storage_failures.max(live);
        s.complete = s.complete && s.storage_failures == 0;
        s
    }

    /// Write `ledger.json` and `ledger-detail.json` as things stand (unsealed) and return the
    /// summary.
    pub async fn write_summary(&self) -> Result<Summary, LedgerError> {
        let (reply, rx) = oneshot::channel();
        self.send_waiting(Msg::WriteSummary { reply }).await?;
        rx.await.unwrap_or_else(|_| {
            Err(self.failed().unwrap_or(LedgerError::Failed { reason: "crashed".into() }))
        })
    }

    /// The durable closure: sync the report, reconcile it line by line against the journal, append
    /// a `seal` bound to the exact last sequence and the journal's digest, sync it, then write
    /// `ledger.json`. Every queued settle is written first (the actor is in order). A failed
    /// seal is a typed error and the run has no closure.
    pub async fn seal(&self) -> Result<Summary, LedgerError> {
        if let Some(e) = self.failed() {
            return Err(e);
        }
        // Every settled call's body line is on disk before the run's closure (a bodies problem only
        // stops them).
        self.flush_bodies().await;
        let (reply, rx) = oneshot::channel();
        self.send_waiting(Msg::Seal { reply }).await?;
        rx.await.unwrap_or_else(|_| {
            Err(self.failed().unwrap_or(LedgerError::Failed { reason: "crashed".into() }))
        })
    }

    /// Stop the actor: close the journal and release the lock. Queued messages are written first.
    pub async fn close(&self) {
        let (reply, rx) = oneshot::channel();
        if self.send_waiting(Msg::Stop { reply }).await.is_ok() && rx.await.is_err() {
            tracing::debug!("ledger actor was already gone");
        }
    }

    pub fn max_record(&self) -> u64 {
        self.max_record
    }

    pub fn dir(&self) -> &Path {
        &self.dir_path
    }
}

enum BodiesMsg {
    Line(Vec<u8>),
    Flush(oneshot::Sender<()>),
}

/// Stop recording call bodies for good, logging once. The writer writes the stop line when it next
/// runs.
fn stop_bodies(shared: &Shared, why: &'static str) {
    let mut s = shared.bodies_stopped.lock().unwrap_or_else(|e| e.into_inner());
    if s.is_none() {
        tracing::warn!(
            why,
            "bodies.jsonl: recording stops for the rest of the run (the ledger is unaffected)"
        );
        *s = Some(why);
    }
}

/// Room kept under the bound for the stop line.
const STOP_LINE_ROOM: u64 = 128;
/// How far back from the end a torn tail or a stop line is looked for at open.
const TAIL_SCAN: u64 = 64 << 20;

/// At open: a last line without its newline (a write torn by a kill) is cut off, so the next line
/// starts clean; and a last line that is a stop line says recording stopped. Returns the length
/// after the repair and the stop reason.
fn repair_tail(f: &File) -> std::io::Result<(u64, Option<&'static str>)> {
    use std::os::unix::fs::FileExt as _;
    let len = f.metadata()?.len();
    let mut end = len;
    let mut buf = vec![0u8; 64 << 10];
    let mut last = [0u8; 1];
    if len > 0 {
        f.read_exact_at(&mut last, len - 1)?;
    }
    if len > 0 && last[0] != b'\n' {
        // Back to just after the last newline, or the start.
        end = 0;
        let mut at = len;
        while at > 0 && len - at < TAIL_SCAN {
            let n = (buf.len() as u64).min(at) as usize;
            at -= n as u64;
            f.read_exact_at(&mut buf[..n], at)?;
            if let Some(i) = buf[..n].iter().rposition(|&b| b == b'\n') {
                end = at + i as u64 + 1;
                break;
            }
        }
        tracing::warn!(torn = len - end, "bodies.jsonl: a torn last line cut off at open");
        f.set_len(end)?;
    }
    // The last complete line, if short, may be a stop line.
    let mut stopped = None;
    if end > 0 {
        let from = end.saturating_sub(STOP_LINE_ROOM * 2);
        let mut tail = vec![0u8; (end - from) as usize];
        f.read_exact_at(&mut tail, from)?;
        let body = &tail[..tail.len() - 1];
        let line = body.iter().rposition(|&b| b == b'\n').map_or(body, |i| &body[i + 1..]);
        if let Ok(v) = serde_json::from_slice::<Value>(line) &&
            v["call"].is_null()
        {
            stopped = match v["stopped"].as_str() {
                Some("cap") => Some("cap"),
                Some("write-error") => Some("write-error"),
                Some("queue-full") => Some("queue-full"),
                _ => None,
            };
        }
    }
    Ok((end, stopped))
}

/// The stop reason a public bodies copy ends with when it can no longer follow the private file.
pub const PUBLIC_COPY_STOPPED: &str = "public-copy";

/// Whether the first `n` bytes of `a` and `b` are equal, read in 64 KiB chunks.
fn same_prefix(a: &File, b: &File, n: u64) -> std::io::Result<bool> {
    use std::os::unix::fs::FileExt as _;
    let (mut x, mut y) = (vec![0u8; 64 << 10], vec![0u8; 64 << 10]);
    let mut at = 0;
    while at < n {
        let k = (x.len() as u64).min(n - at) as usize;
        a.read_exact_at(&mut x[..k], at)?;
        b.read_exact_at(&mut y[..k], at)?;
        if x[..k] != y[..k] {
            return Ok(false);
        }
        at += k as u64;
    }
    Ok(true)
}

/// Append `from[at..len]` to `to` (opened `O_APPEND`), in 64 KiB chunks.
fn append_range(from: &File, to: &File, at: u64, len: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt as _;
    let mut buf = vec![0u8; 64 << 10];
    let mut at = at;
    let mut w = to;
    while at < len {
        let k = (buf.len() as u64).min(len - at) as usize;
        from.read_exact_at(&mut buf[..k], at)?;
        w.write_all(&buf[..k])?;
        at += k as u64;
    }
    w.flush()
}

/// The length of `f` up to and including its last newline (0 without one), scanning back at most
/// [`TAIL_SCAN`] bytes, and whether the last complete line is a public-copy stop line.
fn last_line_end(f: &File) -> std::io::Result<(u64, bool)> {
    use std::os::unix::fs::FileExt as _;
    let len = f.metadata()?.len();
    let mut buf = vec![0u8; 64 << 10];
    let mut at = len;
    let mut end = 0;
    while at > 0 && len - at < TAIL_SCAN {
        let n = (buf.len() as u64).min(at) as usize;
        at -= n as u64;
        f.read_exact_at(&mut buf[..n], at)?;
        if let Some(i) = buf[..n].iter().rposition(|&b| b == b'\n') {
            end = at + i as u64 + 1;
            break;
        }
    }
    let mut stopped = false;
    if end > 0 {
        let from = end.saturating_sub(STOP_LINE_ROOM * 2);
        let mut tail = vec![0u8; (end - from) as usize];
        f.read_exact_at(&mut tail, from)?;
        let body = &tail[..tail.len() - 1];
        let line = body.iter().rposition(|&b| b == b'\n').map_or(body, |i| &body[i + 1..]);
        stopped = serde_json::from_slice::<Value>(line).is_ok_and(|v| {
            v["call"].is_null() && v["stopped"].as_str() == Some(PUBLIC_COPY_STOPPED)
        });
    }
    Ok((end, stopped))
}

/// End a public bodies copy that can no longer follow the private file: cut it back to its last
/// newline (a torn line goes) and append the stop line `{"call": null, "stopped": "public-copy",
/// "t"}` unless it already ends with one, so the collector writes `calls/stopped.json` and a
/// shortened copy never reads as complete. Best effort: a failure is logged.
fn stop_public(p: &File) {
    let r = last_line_end(p).and_then(|(end, stopped)| {
        p.set_len(end)?;
        if !stopped {
            let mut w = p;
            w.write_all(&crate::bodies::stopped_line(PUBLIC_COPY_STOPPED, now_ms()))?;
            w.flush()?;
        }
        Ok(())
    });
    if let Err(e) = r {
        tracing::warn!(error = %e, "public bodies.jsonl stop line not written");
    }
}

/// Open the native host's pre-created `public/bodies.jsonl` for the writer's copy and bring it to
/// the private file `private` as repaired (`len` bytes): the two are then byte for byte equal.
/// A copy that is a byte prefix of the private file gets the missing bytes appended (a killed or
/// failed process left it short: nothing is lost). A longer copy whose first `len` bytes are the
/// private file is cut back to `len` (the torn line the private file just had cut off). Any other
/// copy cannot follow: it is cut back to its last newline and ends with the `public-copy` stop line
/// ([`stop_public`]), and this process publishes nothing more.
fn public_copy(path: &Path, private: &File, len: u64) -> Option<File> {
    let f = match crate::server::open_public_with(path, libc::O_RDWR | libc::O_APPEND) {
        Ok(f) => f,
        Err(why) => {
            tracing::warn!(path = %path.display(), why = %why, "public bodies not opened: no call bodies are published");
            return None;
        }
    };
    let synced = (|| {
        let have = f.metadata()?.len();
        if !same_prefix(&f, private, have.min(len))? {
            return Ok(false);
        }
        if have > len {
            f.set_len(len)?;
        } else if have < len {
            append_range(private, &f, have, len)?;
        }
        Ok::<bool, std::io::Error>(true)
    })();
    match synced {
        Ok(true) => Some(f),
        Ok(false) => {
            tracing::warn!(path = %path.display(), "public bodies.jsonl differs from bodies.jsonl: it ends stopped and no call bodies are published");
            stop_public(&f);
            None
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "public bodies.jsonl not brought to bodies.jsonl: it ends stopped and no call bodies are published");
            stop_public(&f);
            None
        }
    }
}

/// The `bodies.jsonl` writer: one OS thread owns the file and does the blocking writes (write_all +
/// flush per line, synced on a flush request), so a large body never holds an executor thread or
/// the journal's writer. Its bound counts every byte on disk, keeping room for the stop line.
/// Reaching it, a failed write or sync, or a stop set by the async side (`queue-full`) stops
/// recording: the stop line is appended once (when the file takes it) and every later line is
/// dropped. Nothing here fails the ledger. The thread ends when every [`Ledger`] is dropped.
///
/// With a `public` copy (native, [`Config::public_bodies`]) each line the private file took is
/// appended there next, flushed and never synced, as `public/calls.jsonl` is: the same bytes in the
/// same order, so the copy equals the private file. A failed copy write stops the copy only (logged
/// once): it is cut back to its last newline and ends with the `public-copy` stop line
/// ([`stop_public`]). The copy is never written when the private write failed.
struct BodiesWriter;

impl BodiesWriter {
    fn start(
        f: File,
        public: Option<File>,
        len: u64,
        limit: u64,
        marked: bool,
        shared: Arc<Shared>,
    ) -> std::io::Result<SyncSender<BodiesMsg>> {
        let (tx, rx) = sync_channel::<BodiesMsg>(BODIES_QUEUE);
        std::thread::Builder::new().name("bodies-jsonl".into()).spawn(move || {
            let mut len = len;
            let mut marked = marked;
            let mut public = public;
            let mut write = |text: &[u8]| {
                let mut w = &f;
                w.write_all(text).and_then(|_| w.flush())?;
                if let Some(p) = &public {
                    let mut w = p;
                    if let Err(e) = w.write_all(text).and_then(|_| w.flush()) {
                        tracing::warn!(error = %e, "public bodies.jsonl not written: it ends stopped and no further call bodies are published");
                        stop_public(p);
                        public = None;
                    }
                }
                Ok::<(), std::io::Error>(())
            };
            for m in rx {
                if let BodiesMsg::Line(text) = &m &&
                    shared.bodies_stopped.lock().unwrap_or_else(|e| e.into_inner()).is_none()
                {
                    let fits = len
                        .checked_add(text.len() as u64)
                        .and_then(|t| t.checked_add(STOP_LINE_ROOM));
                    if fits.is_none_or(|t| t > limit) {
                        stop_bodies(&shared, "cap");
                    } else if let Err(e) = write(text) {
                        tracing::warn!(error = %e, "bodies.jsonl line not written");
                        stop_bodies(&shared, "write-error");
                    } else {
                        len += text.len() as u64;
                    }
                }
                if let BodiesMsg::Flush(_) = &m &&
                    shared.bodies_stopped.lock().unwrap_or_else(|e| e.into_inner()).is_none() &&
                    let Err(e) = f.sync_all()
                {
                    tracing::warn!(error = %e, "bodies.jsonl not synced");
                    stop_bodies(&shared, "write-error");
                }
                let stopped = *shared.bodies_stopped.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(why) = stopped &&
                    !marked
                {
                    marked = true;
                    let line = crate::bodies::stopped_line(why, now_ms());
                    if let Err(e) = write(&line).and_then(|_| f.sync_all()) {
                        tracing::warn!(error = %e, "bodies.jsonl stop line not written");
                    }
                }
                if let BodiesMsg::Flush(ack) = m &&
                    ack.send(()).is_err()
                {
                    tracing::debug!("bodies flush reply dropped");
                }
            }
        })?;
        Ok(tx)
    }
}

fn fail(shared: &Shared, reason: &str) {
    let mut f = shared.failed.lock().unwrap_or_else(|e| e.into_inner());
    if f.is_none() {
        tracing::error!(reason, "ledger failed; admission stops");
        *f = Some(reason.to_string());
        shared.storage_failures.fetch_add(1, Ordering::SeqCst);
    }
}

/// Read a file the actor holds, whole and bounded, from its start.
fn read_whole(f: &File, path: PathBuf) -> Result<Vec<u8>, LedgerError> {
    let io =
        |op: &'static str, e: std::io::Error| LedgerError::Io { path: path.clone(), op, source: e };
    let mut f = f;
    f.seek(std::io::SeekFrom::Start(0)).map_err(|e| io("seek", e))?;
    let mut bytes = Vec::new();
    f.take(crate::journal::MAX_JOURNAL_READ + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| io("read", e))?;
    if bytes.len() as u64 > crate::journal::MAX_JOURNAL_READ {
        return Err(LedgerError::UnsafePath { path, why: "over the read bound".into() });
    }
    Ok(bytes)
}

/// What one batch did to the in-memory state, to undo on a failed write.
enum Undo {
    Admit {
        agent: String,
        call: u64,
    },
    Settle {
        call: u64,
        prev: Stage,
        agent: String,
        input: u64,
        output: u64,
        cached: u64,
        failed: bool,
    },
}

struct Actor {
    dir: File,
    dir_path: PathBuf,
    lock: File,
    lock_id: (u64, u64),
    journal: File,
    journal_id: (u64, u64),
    spend: File,
    /// Bytes of `spend.jsonl` on disk, refusal lines included: bounded by
    /// `limits.max_spend_bytes`.
    spend_len: u64,
    replay: Replay,
    /// SHA-256 of every journal byte on disk.
    hasher: Sha256,
    limits: Limits,
    faults: Faults,
    shared: Arc<Shared>,
    appends: u64,
    syncs: u64,
    batches: u64,
    crashed: bool,
    /// The seal this process wrote and what it was bound to: a later seal request on the unchanged
    /// run returns it.
    retained: Option<Retained>,
    /// The report check the seal bound (`spend.jsonl`'s lines and digest), kept for every later
    /// projection.
    sealed_spend: Option<SpendCheck>,
}

/// A seal written by this process, with the exact state it closed.
struct Retained {
    seal: crate::journal::SealInfo,
    /// Journal bytes and their SHA-256, seal included.
    journal_bytes: u64,
    journal_digest: String,
    spend_bytes: u64,
    summary: Summary,
}

impl Actor {
    fn run(mut self, rx: Receiver<Msg>, shared: Arc<Shared>) {
        loop {
            let first = match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            };
            let mut batch = vec![first];
            while batch.len() < BATCH {
                match rx.try_recv() {
                    Ok(m) => batch.push(m),
                    Err(_) => break,
                }
            }
            self.batches += 1;
            if let Some(stall) = &self.faults.stall {
                let stalled = self.faults.stalled.as_ref();
                while stall.load(Ordering::SeqCst) {
                    if let Some(s) = stalled {
                        s.store(true, Ordering::SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                if let Some(s) = stalled {
                    s.store(false, Ordering::SeqCst);
                }
            }
            if self.faults.die_at.is_some_and(|n| self.batches >= n) {
                tracing::error!("ledger writer exiting (test fault)");
                fail(&shared, "writer_died");
                return;
            }
            if self.process(batch) {
                return;
            }
        }
        tracing::info!("ledger actor stopped");
    }

    fn refuse_all(&mut self, batch: Vec<Msg>, reason: &str) -> bool {
        for m in batch {
            match m {
                Msg::Admit { reply, .. } => {
                    if reply
                        .send(Err(AdmitError::Ledger(LedgerError::Failed {
                            reason: reason.into(),
                        })))
                        .is_err()
                    {
                        tracing::debug!("admit reply dropped");
                    }
                }
                Msg::Settle { reply: Some(reply), .. } => {
                    if reply.send(Err(LedgerError::Failed { reason: reason.into() })).is_err() {
                        tracing::debug!("settle reply dropped");
                    }
                }
                Msg::Settle { reply: None, .. } | Msg::Response { .. } | Msg::Report(_) => {}
                Msg::WriteSummary { reply } | Msg::Seal { reply } => {
                    if reply.send(Err(LedgerError::Failed { reason: reason.into() })).is_err() {
                        tracing::debug!("summary reply dropped");
                    }
                }
                Msg::Stop { reply } => {
                    self.release_files();
                    if reply.send(()).is_err() {
                        tracing::debug!("stop reply dropped");
                    }
                    return true;
                }
            }
        }
        false
    }

    /// Handle one batch; true when the actor must exit.
    fn process(&mut self, batch: Vec<Msg>) -> bool {
        let failed = self.shared.failed.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(reason) = failed.or_else(|| self.crashed.then(|| "crashed".to_string())) {
            return self.refuse_all(batch, &reason);
        }
        let mut records: Vec<Record> = Vec::new();
        let mut undo: Vec<Undo> = Vec::new();
        let mut admit_replies: Vec<(oneshot::Sender<Result<Admitted, AdmitError>>, Admitted)> =
            Vec::new();
        let mut settle_replies: Vec<oneshot::Sender<Result<(), LedgerError>>> = Vec::new();
        let mut settled_calls: Vec<u64> = Vec::new();
        let mut reports: Vec<Spend> = Vec::new();
        let mut stop: Option<oneshot::Sender<()>> = None;
        let mut summaries: Vec<oneshot::Sender<Result<Summary, LedgerError>>> = Vec::new();
        let mut seals: Vec<oneshot::Sender<Result<Summary, LedgerError>>> = Vec::new();
        let mut kinds = (false, false, false); // admit, response, settle
        let now = now_ms();
        for m in batch {
            match m {
                Msg::Admit { req, reply } => match self.admit(&req, now, &mut records, &mut undo) {
                    Ok(a) => {
                        kinds.0 = true;
                        if req.mock.is_some() {
                            settled_calls.push(a.call);
                        }
                        admit_replies.push((reply, a));
                    }
                    Err(e) => {
                        if reply.send(Err(e)).is_err() {
                            tracing::debug!("admit reply dropped");
                        }
                    }
                },
                Msg::Response { call, status } => {
                    let seq = self.replay.last_seq + 1;
                    let rec = Record::Response { seq, call, status, at_ms: now };
                    match self.replay.apply(&rec, 0, 0) {
                        Ok(()) => {
                            kinds.1 = true;
                            records.push(rec);
                        }
                        Err(e) => tracing::warn!(call, error = %e, "response record refused"),
                    }
                }
                Msg::Settle { req, reply } => match self.settle(&req, now, &mut records, &mut undo)
                {
                    Ok(()) => {
                        kinds.2 = true;
                        settled_calls.push(req.call);
                        if let Some(r) = reply {
                            settle_replies.push(r);
                        }
                    }
                    Err(e) => {
                        tracing::warn!(call = req.call, error = %e, "settle refused");
                        if let Some(r) = reply &&
                            r.send(Err(e)).is_err()
                        {
                            tracing::debug!("settle reply dropped");
                        }
                    }
                },
                Msg::Report(line) => reports.push(line),
                Msg::WriteSummary { reply } => summaries.push(reply),
                Msg::Seal { reply } => seals.push(reply),
                Msg::Stop { reply } => stop = Some(reply),
            }
        }
        let result = if records.is_empty() { Ok(()) } else { self.append_records(&records) };
        match result {
            Ok(()) => {
                // The report follows the journal: settled calls' lines, then refusals. A line not
                // written (its cap or I/O) is a storage failure: admission stops
                // and the run cannot complete. The journaled records stand (nothing
                // committed is undone); no later line is written after the first that was not.
                let mut report_failed: Option<String> = None;
                for call in &settled_calls {
                    let line = self.replay.calls.get(call).and_then(|c| c.spend_line(*call));
                    if let Some(line) = line &&
                        let Err(e) = self.report(&line)
                    {
                        tracing::error!(call, error = %e, "spend.jsonl line not written: the ledger fails");
                        fail(&self.shared, &e.to_string());
                        report_failed = Some(e.to_string());
                        break;
                    }
                }
                if report_failed.is_none() && self.replay.seal.is_some() {
                    // Only this writer knows the seal state: once sealed, the report's bytes are
                    // bound by the seal, so a refusal (no call, no money) is
                    // counted and logged, never appended.
                    for line in &reports {
                        self.shared.refused_after_seal.fetch_add(1, Ordering::SeqCst);
                        tracing::warn!(agent = %line.agent, status = line.status, "refusal after the seal: counted, not written");
                    }
                } else if report_failed.is_none() {
                    for line in &reports {
                        if let Err(e) = self.report(line) {
                            tracing::error!(error = %e, "spend.jsonl refusal line not written: the ledger fails");
                            fail(&self.shared, &e.to_string());
                            report_failed = Some(e.to_string());
                            break;
                        }
                    }
                }
                self.publish(None);
                if let Some(reason) = report_failed {
                    // The batch's admissions are journaled but never forwarded: recovery holds them
                    // as uncertain.
                    for (reply, _) in admit_replies.drain(..) {
                        let e = AdmitError::Ledger(LedgerError::Failed { reason: reason.clone() });
                        if reply.send(Err(e)).is_err() {
                            tracing::debug!("admit reply dropped");
                        }
                    }
                }
                let crash = match self.faults.crash_after {
                    Some(CrashPoint::AdmitSynced) if kinds.0 => Some("admit_synced"),
                    Some(CrashPoint::Response) if kinds.1 => Some("response"),
                    Some(CrashPoint::Settle) if kinds.2 => Some("settle"),
                    _ => None,
                };
                if let Some(point) = crash {
                    self.crash(point);
                    return false; // the batch's waiters hear nothing, as from a dead process
                }
                for (reply, a) in admit_replies {
                    if reply.send(Ok(a)).is_err() {
                        tracing::debug!(
                            call = a.call,
                            "admit reply dropped: the handler is gone; the call still settles"
                        );
                    }
                }
                for r in settle_replies {
                    if r.send(Ok(())).is_err() {
                        tracing::debug!("settle reply dropped");
                    }
                }
                if self.faults.crash_after == Some(CrashPoint::Forwarded) && kinds.0 {
                    self.crash("forwarded");
                }
            }
            Err(e) => {
                let reason = e.to_string();
                fail(&self.shared, &reason);
                self.undo(undo);
                self.publish(None);
                for (reply, _) in admit_replies {
                    if reply
                        .send(Err(AdmitError::Ledger(LedgerError::Failed {
                            reason: reason.clone(),
                        })))
                        .is_err()
                    {
                        tracing::debug!("admit reply dropped");
                    }
                }
                for r in settle_replies {
                    if r.send(Err(LedgerError::Failed { reason: reason.clone() })).is_err() {
                        tracing::debug!("settle reply dropped");
                    }
                }
            }
        }
        for reply in summaries {
            let r = self.write_summary(None);
            if reply.send(r).is_err() {
                tracing::debug!("summary reply dropped");
            }
        }
        for reply in seals {
            let r = self.seal();
            if reply.send(r).is_err() {
                tracing::debug!("seal reply dropped");
            }
        }
        if let Some(reply) = stop {
            // The files (and the lock) are released before the reply, so a next owner can open at
            // once.
            self.release_files();
            if reply.send(()).is_err() {
                tracing::debug!("stop reply dropped");
            }
            return true;
        }
        false
    }

    /// Replace the descriptors with ones that cannot be written; the originals close and the lock
    /// is released.
    fn release_files(&mut self) {
        if let Ok(dev_null) = File::open("/dev/null") {
            if let Ok(n2) = dev_null.try_clone() {
                self.lock = n2;
            }
            if let Ok(n3) = dev_null.try_clone() {
                self.spend = n3;
            }
            self.journal = dev_null;
        }
    }

    fn admit(
        &mut self,
        req: &AdmitRequest,
        now: i64,
        records: &mut Vec<Record>,
        undo: &mut Vec<Undo>,
    ) -> Result<Admitted, AdmitError> {
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err(AdmitError::Ledger(LedgerError::Stopped));
        }
        if let Some((call, why)) = self.replay.last_block {
            return Err(AdmitError::Ledger(LedgerError::Blocked { why: why.name(), call }));
        }
        if self.replay.calls.len() as u64 >= self.limits.max_calls {
            return Err(AdmitError::Ledger(LedgerError::Full {
                which: "calls",
                limit: self.limits.max_calls,
            }));
        }
        let pending: u64 = records.iter().map(|r| r.encode().len() as u64).sum();
        let margin = 4 * u64::from(self.limits.max_record_bytes) * (self.replay.books.open() + 1);
        if self.replay.bytes.saturating_add(pending).saturating_add(margin) > self.limits.max_bytes
        {
            return Err(AdmitError::Ledger(LedgerError::Full {
                which: "bytes",
                limit: self.limits.max_bytes,
            }));
        }
        self.replay.books.check(&req.agent, req.tokens, now).map_err(AdmitError::Refused)?;
        let seq = self.replay.last_seq + 1;
        let reserve = Record::Reserve {
            seq,
            call: seq,
            agent: req.agent.clone(),
            request: req.request.clone(),
            route: req.route.clone(),
            model: req.model.clone(),
            tokens: req.tokens,
            est_in: req.est_in,
            max_out: req.max_out,
            at_ms: now,
        };
        let size = reserve.encode().len() as u64;
        if size > u64::from(self.limits.max_record_bytes) {
            return Err(AdmitError::Ledger(LedgerError::RecordTooLarge { seq, bytes: size }));
        }
        let second = match req.mock {
            None => Record::Dispatch { seq: seq + 1, call: seq, at_ms: now },
            Some((input, output)) => Record::Settle {
                seq: seq + 1,
                call: seq,
                outcome: Outcome::Mock,
                input,
                output,
                cached: 0,
                status: 200,
                ms: 0,
                error: None,
            },
        };
        self.replay.apply(&reserve, 0, 0).map_err(AdmitError::Ledger)?;
        undo.push(Undo::Admit { agent: req.agent.clone(), call: seq });
        self.replay.apply(&second, 0, 0).map_err(AdmitError::Ledger)?;
        if let Some((input, output)) = req.mock {
            undo.push(Undo::Settle {
                call: seq,
                prev: Stage::Reserved,
                agent: req.agent.clone(),
                input,
                output,
                cached: 0,
                failed: false,
            });
        }
        records.push(reserve);
        records.push(second);
        Ok(Admitted { call: seq, at_ms: now })
    }

    fn settle(
        &mut self,
        req: &SettleRequest,
        now: i64,
        records: &mut Vec<Record>,
        undo: &mut Vec<Undo>,
    ) -> Result<(), LedgerError> {
        let c = self.replay.calls.get(&req.call).ok_or(LedgerError::IllegalTransition {
            call: req.call,
            from: "unknown",
            to: "settled",
        })?;
        if let Stage::Settled(_) = c.stage {
            return Err(LedgerError::AlreadySettled { call: req.call });
        }
        let (prev, agent) = (c.stage, c.agent.clone());
        let seq = self.replay.last_seq + 1;
        let settle = Record::Settle {
            seq,
            call: req.call,
            outcome: req.outcome,
            input: req.input,
            output: req.output,
            cached: req.cached,
            status: req.status,
            ms: req.ms,
            error: req.error.clone(),
        };
        self.replay.apply(&settle, 0, 0).map_err(|e| match e {
            LedgerError::InvalidJournal { .. } => {
                LedgerError::IllegalTransition { call: req.call, from: prev.name(), to: "settled" }
            }
            e => e,
        })?;
        undo.push(Undo::Settle {
            call: req.call,
            prev,
            agent,
            input: req.input,
            output: req.output,
            cached: req.cached,
            failed: req.outcome == Outcome::UpstreamError,
        });
        records.push(settle);
        // Unknown usage (`reservation`) is charged at the reservation and counted; the run goes
        // on. Only an uncertain outcome blocks it.
        let why = match req.outcome {
            Outcome::Uncertain => Some(BlockWhy::Uncertain),
            _ => None,
        };
        if let Some(why) = why {
            let block = Record::Block { seq: seq + 1, why, call: req.call, at_ms: now };
            self.replay.apply(&block, 0, 0)?;
            records.push(block);
        }
        Ok(())
    }

    fn undo(&mut self, undo: Vec<Undo>) {
        for u in undo.into_iter().rev() {
            match u {
                Undo::Admit { agent, call } => {
                    self.replay.books.revert_hold(&agent, call);
                    if self.replay.calls.remove(&call).is_none() {
                        tracing::debug!(call, "undo of an unknown call");
                    }
                }
                Undo::Settle { call, prev, agent, input, output, cached, failed } => {
                    if let Some(c) = self.replay.calls.get_mut(&call) {
                        c.stage = prev;
                        c.settled = None;
                    }
                    self.replay.books.unsettle(&agent, input, output, cached, failed);
                }
            }
        }
        // The seq counter and block state follow the records on disk; a failed ledger writes no
        // more, so leaving last_seq ahead is harmless, but the snapshot stays honest about
        // holds.
    }

    fn check_owner(&self) -> Result<(), LedgerError> {
        use std::os::unix::fs::MetadataExt as _;
        for (file, name, id) in
            [(&self.lock, LOCK, self.lock_id), (&self.journal, JOURNAL, self.journal_id)]
        {
            let path = self.dir_path.join(name);
            let m = file.metadata().map_err(|e| LedgerError::Io {
                path: path.clone(),
                op: "stat",
                source: e,
            })?;
            if m.nlink() != 1 {
                return Err(LedgerError::LockLost { path, what: "unlinked or hard-linked" });
            }
            match safeopen::identity_at(&self.dir, OsStr::new(name)) {
                Ok(now) if now == id => {}
                Ok(_) => return Err(LedgerError::LockLost { path, what: "replaced" }),
                Err(_) => return Err(LedgerError::LockLost { path, what: "removed" }),
            }
        }
        Ok(())
    }

    /// Write and sync `records` as one batch. The caller has already applied them to the replay
    /// (and undoes on error). On success the journal's running digest and size follow.
    fn append_records(&mut self, records: &[Record]) -> Result<(), LedgerError> {
        let mut buf = Vec::new();
        for r in records {
            let line = r.encode();
            if line.len() as u64 > u64::from(self.limits.max_record_bytes) {
                return Err(LedgerError::RecordTooLarge { seq: r.seq(), bytes: line.len() as u64 });
            }
            buf.extend(line);
        }
        // The journal's absolute bound, for every record (open, recovery, seal included), before
        // any byte is written. Admission keeps a margin under it so in-flight calls can
        // finish and the run can seal.
        match self.replay.bytes.checked_add(buf.len() as u64) {
            Some(total) if total <= self.limits.max_bytes => {}
            _ => return Err(LedgerError::Full { which: "bytes", limit: self.limits.max_bytes }),
        }
        let path = self.dir_path.join(JOURNAL);
        let io = |op: &'static str, e: std::io::Error| LedgerError::Io {
            path: path.clone(),
            op,
            source: e,
        };
        self.check_owner()?;
        self.appends += 1;
        let mut j = &self.journal;
        if self.faults.fail_append_at == Some(self.appends) {
            return Err(io("append", std::io::Error::other("injected append failure")));
        }
        if self.faults.partial_append_at == Some(self.appends) {
            let half = buf.len() / 2;
            j.write_all(&buf[..half]).map_err(|e| io("append", e))?;
            return Err(io("append", std::io::Error::other("injected partial append")));
        }
        j.write_all(&buf).map_err(|e| io("append", e))?;
        self.check_owner()?;
        self.syncs += 1;
        if !self.faults.sync_delay.is_zero() {
            std::thread::sleep(self.faults.sync_delay);
        }
        if self.faults.fail_sync_at == Some(self.syncs) {
            return Err(io("sync", std::io::Error::other("injected sync failure")));
        }
        if self.faults.fail_seal_sync && records.iter().any(|r| matches!(r, Record::Seal { .. })) {
            return Err(io("sync", std::io::Error::other("injected seal sync failure")));
        }
        self.journal.sync_all().map_err(|e| io("sync", e))?;
        self.hasher.update(&buf);
        self.replay.bytes += buf.len() as u64;
        Ok(())
    }

    /// One report line, appended and flushed (synced at the seal), then announced.
    fn report(&mut self, line: &Spend) -> Result<(), LedgerError> {
        let path = self.dir_path.join(SPEND);
        let io = |op: &'static str, e: std::io::Error| LedgerError::Io {
            path: path.clone(),
            op,
            source: e,
        };
        let mut text = serde_json::to_vec(line).expect("a Spend serializes");
        text.push(b'\n');
        // The report's bound counts every line, refusals included, independently of the journal's:
        // reaching it is terminal (the caller fails the ledger: nothing more is written and
        // the run cannot complete).
        let total = match self.spend_len.checked_add(text.len() as u64) {
            Some(t) if t <= self.limits.max_spend_bytes => t,
            _ => {
                return Err(LedgerError::Full {
                    which: "spend bytes",
                    limit: self.limits.max_spend_bytes,
                })
            }
        };
        let mut f = &self.spend;
        // A failed or partial write leaves the on-disk size unknown; the caller fails the ledger
        // either way.
        f.write_all(&text).and_then(|_| f.flush()).map_err(|e| io("append", e))?;
        self.spend_len = total;
        if self.shared.booked.send(line.clone()).is_err() {
            tracing::trace!("no booking subscriber");
        }
        Ok(())
    }

    fn publish(&self, spend: Option<&SpendCheck>) {
        // Once sealed, every later projection keeps the seal's report check: a refusal after the
        // seal (counted, not written) must not republish the summary as unreconciled
        // (mapw11: `complete` flipped back to false while agents were still being refused
        // after the close, and the controller failed the run).
        let spend = spend.or(self.sealed_spend.as_ref());
        let storage_failures = self.shared.storage_failures.load(Ordering::SeqCst);
        let snap = Snapshot {
            totals: self.replay.books.totals(),
            summary: self.replay.summary(storage_failures, spend),
        };
        *self.shared.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = snap;
    }

    /// `ledger.json` (the 8-field wire view) and `ledger-detail.json` (the full summary), each
    /// written whole and synced.
    fn write_summary(&mut self, spend: Option<&SpendCheck>) -> Result<Summary, LedgerError> {
        // Sealed: the summaries on disk are the seal's; an unsealed rewrite (spend None) must not
        // replace them.
        if self.replay.seal.is_some() {
            return self.resealed();
        }
        let rendered = match self.render_summary(spend) {
            Ok(r) => r,
            Err(e) => {
                fail(&self.shared, &e.to_string());
                self.publish(None);
                return Err(e);
            }
        };
        self.write_rendered(rendered)
    }

    /// Both summary files serialized and checked against their bound, before either file is opened
    /// (and truncated).
    fn render_summary(
        &self,
        spend: Option<&SpendCheck>,
    ) -> Result<(Summary, Vec<u8>, Vec<u8>), LedgerError> {
        let storage_failures = self.shared.storage_failures.load(Ordering::SeqCst);
        let s = self.replay.summary(storage_failures, spend);
        let mut wire = serde_json::to_vec_pretty(&s.wire()).expect("a LedgerSummary serializes");
        wire.push(b'\n');
        let mut detail = serde_json::to_vec_pretty(&s).expect("a Summary serializes");
        detail.push(b'\n');
        let bound = self.faults.summary_bound.unwrap_or(MAX_SUMMARY_BYTES);
        for (which, text) in [("summary bytes", &wire), ("detail bytes", &detail)] {
            if text.len() as u64 > bound {
                return Err(LedgerError::Full { which, limit: bound });
            }
        }
        Ok((s, wire, detail))
    }

    fn write_rendered(
        &mut self,
        (s, wire, detail): (Summary, Vec<u8>, Vec<u8>),
    ) -> Result<Summary, LedgerError> {
        for (name, text) in [(SUMMARY, wire), (DETAIL, detail)] {
            let path = self.dir_path.join(name);
            let io = |op: &'static str, e: std::io::Error| LedgerError::Io {
                path: path.clone(),
                op,
                source: e,
            };
            let mut f = safeopen::open_in(
                &self.dir,
                OsStr::new(name),
                libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
                0o600,
            )
            .map_err(|e| io("open", e))?;
            f.write_all(&text).map_err(|e| io("write", e))?;
            f.sync_all().map_err(|e| io("sync", e))?;
        }
        Ok(s)
    }

    /// The durable closure (see `Ledger::seal`).
    fn seal(&mut self) -> Result<Summary, LedgerError> {
        if self.replay.seal.is_some() {
            return self.resealed();
        }
        let spend_path = self.dir_path.join(SPEND);
        let io = |op: &'static str, e: std::io::Error| LedgerError::Io {
            path: spend_path.clone(),
            op,
            source: e,
        };
        self.spend.sync_all().map_err(|e| io("sync", e))?;
        let bytes = read_whole(&self.spend, spend_path.clone())?;
        let check = reconcile_spend(&self.replay, &bytes, &spend_path)?;
        let missing =
            self.replay.settled_calls().filter(|(c, _)| !check.calls.contains_key(c)).count();
        if missing > 0 {
            return Err(LedgerError::ReportMismatch {
                why: format!("{missing} settled calls have no report line"),
            });
        }
        let seal = Record::Seal {
            seq: self.replay.last_seq + 1,
            at_ms: now_ms(),
            last_seq: self.replay.last_seq,
            digest: hex::encode(self.hasher.clone().finalize()),
            spend_lines: check.lines,
            spend_digest: sha256_hex(&bytes),
            storage_failures: self.shared.storage_failures.load(Ordering::SeqCst),
        };
        self.replay.apply(&seal, 0, 0)?;
        // The sealed summaries are rendered and bounded before the seal is written: a seal is never
        // left without its `ledger.json`.
        let rendered = self.render_summary(Some(&check)).and_then(|r| {
            self.append_records(std::slice::from_ref(&seal))?;
            Ok(r)
        });
        let rendered = match rendered {
            Ok(r) => r,
            Err(e) => {
                // The seal is not on disk: the projection must not claim it.
                self.replay.seal = None;
                self.replay.last_seq -= 1;
                fail(&self.shared, &e.to_string());
                self.publish(None);
                return Err(e);
            }
        };
        let s =
            self.write_rendered(rendered).inspect_err(|e| fail(&self.shared, &e.to_string()))?;
        self.publish(Some(&check));
        self.sealed_spend = Some(check);
        self.retained = Some(Retained {
            seal: self.replay.seal.clone().expect("the seal was just applied"),
            journal_bytes: self.replay.bytes,
            journal_digest: hex::encode(self.hasher.clone().finalize()),
            spend_bytes: bytes.len() as u64,
            summary: s.clone(),
        });
        Ok(s)
    }

    /// A seal request on a run this process already sealed (the finalizer, then shutdown):
    /// idempotent only while nothing changed since the seal. The retained seal is verified
    /// against the files as they are (last seq, journal bytes and digest, report bytes, line
    /// count and digest) and its summary returned with no append; anything else is the typed
    /// refusal a second seal gets.
    fn resealed(&mut self) -> Result<Summary, LedgerError> {
        let changed = match self.unchanged_since_seal() {
            Ok(Some(s)) => return Ok(s),
            Ok(None) => "nothing retained".to_string(),
            Err(what) => what,
        };
        let e = LedgerError::InvalidJournal {
            line: self.replay.lines + 1,
            offset: self.replay.bytes,
            why: format!("seal after the seal; only an open may follow it ({changed})"),
        };
        if self.retained.is_some() {
            fail(&self.shared, &e.to_string());
            self.publish(None);
        }
        Err(e)
    }

    /// The retained summary when the run is exactly as sealed; `Ok(None)` when this process wrote
    /// no seal.
    fn unchanged_since_seal(&mut self) -> Result<Option<Summary>, String> {
        let Some(r) = &self.retained else { return Ok(None) };
        if self.replay.seal.as_ref() != Some(&r.seal) || self.replay.last_seq != r.seal.seq {
            return Err("journal records after the seal".into());
        }
        if self.replay.bytes != r.journal_bytes {
            return Err("journal size".into());
        }
        let (journal_bytes, journal_digest, spend_bytes) =
            (r.journal_bytes, r.journal_digest.clone(), r.spend_bytes);
        let (spend_lines, spend_digest) = (r.seal.spend_lines, r.seal.spend_digest.clone());
        let summary = r.summary.clone();
        self.check_owner().map_err(|e| e.to_string())?;
        let journal =
            read_whole(&self.journal, self.dir_path.join(JOURNAL)).map_err(|e| e.to_string())?;
        if journal.len() as u64 != journal_bytes || sha256_hex(&journal) != journal_digest {
            return Err("journal bytes".into());
        }
        let spend_path = self.dir_path.join(SPEND);
        let spend = read_whole(&self.spend, spend_path.clone()).map_err(|e| e.to_string())?;
        if spend.len() as u64 != spend_bytes || sha256_hex(&spend) != spend_digest {
            return Err("report bytes".into());
        }
        let check =
            reconcile_spend(&self.replay, &spend, &spend_path).map_err(|e| e.to_string())?;
        if check.lines != spend_lines {
            return Err("report lines".into());
        }
        Ok(Some(summary))
    }

    fn crash(&mut self, point: &str) {
        tracing::error!(
            point,
            "ledger actor crashing (test hook): files closed, nothing more is written"
        );
        self.crashed = true;
        self.release_files();
        fail(&self.shared, &format!("crashed at {point} (test hook)"));
    }
}
