//! Root's immutable receipts, read through the registered evidence descriptor only
//! (`openat` from it, `O_NOFOLLOW`, never a path string), each judged on its opened descriptor:
//! regular, uid 0, gid witness, mode 0440, one link, bounded; strict JSON then the real
//! `openswarm_lifecycle::store::Receipt`; protocol, run, config, sequence, per-handle bindings,
//! startup digest (`store::startup_digest`), roles, facts, stop readback, host faults.
//!
//! The chain is judged twice over: [`ReceiptDir`] walks the directory (`evidence/` 0750 or 0710,
//! `receipts/` 0750, every `event-%012d.json` 0440 with one link, all owned by root and the Witness
//! group) and hands the bytes to [`verify_chain`], the pure verifier every refusal comes from. A
//! refusal names the receipt's sequence and the binding that failed; it never echoes receipt bytes.
// OWNER: evidence.

use std::{
    collections::BTreeMap,
    io::Read as _,
    os::fd::{AsFd, OwnedFd},
};

use openswarm_lifecycle::{
    protocol::{FactsState, Failure, Handle, RecipeDigest, RequestId, Role, RootFact, State},
    store::{startup_digest, Receipt},
};
use rustix::fs::{FileType, Mode, OFlags};
use serde_json::Value;

use crate::{
    sha256_prefixed, Evidence, EvidenceFacts, GuestFacts, Registration, WitnessError, WorldFact,
};

/// The largest receipt read (the helper's own bound, `store.rs`).
pub const MAX_RECEIPT: u64 = 128 << 10;
/// The receipts subdirectory.
pub const RECEIPTS: &str = "receipts";
/// The receipt protocol every receipt names: the helper's literal (`store.rs` exports no
/// constant). Any other value is refused; no multi-version acceptance.
// FOLLOW-UP: v2 when the helper bumps the receipt protocol (C11 snapshots).
pub const RECEIPT_PROTOCOL: &str = "openswarm.lifecycle.receipt.v1";
/// Receipts one guest may add to the chain, at most, for [`MAX_RECEIPTS`]. A guest's receipts are
/// its lifecycle states and its facts (~26 probes, the timings, one or more per episode): ~56 per
/// guest in a 300 s, 12-episode run (r1017-040157: 11,414 receipts for 202 guests, 7.4 MB).
pub const RECEIPTS_PER_GUEST: usize = 128;
/// Most receipts one chain may hold: every guest the helper may own
/// ([`openswarm_lifecycle::config::MAX_GUESTS`]) at [`RECEIPTS_PER_GUEST`]. The bytes stay bounded
/// by [`MAX_CHAIN_BYTES`]. A flat 8192 refused the seal of every 200-agent run (#12).
pub const MAX_RECEIPTS: usize = openswarm_lifecycle::config::MAX_GUESTS * RECEIPTS_PER_GUEST;
// The observed 200-agent chain and a full helper at its rate fit; at the observed ~650 bytes a
// receipt the byte budget, not the count, is the outer bound.
const _: () = assert!(11_414 <= MAX_RECEIPTS);
const _: () = assert!(openswarm_lifecycle::config::MAX_GUESTS * 56 <= MAX_RECEIPTS);
const _: () = assert!(MAX_RECEIPTS as u64 * 650 > MAX_CHAIN_BYTES);
/// Most receipt bytes read in one verification (C2's evidence budget).
pub const MAX_CHAIN_BYTES: u64 = openswarm_record::safe::MAX_EVIDENCE_BYTES;
/// The `Log` line the helper retains when the relay refused a second connection (no public
/// `HostFault` variant exists; the fault is this line plus `failure: evidence_incomplete`).
pub const RELAY_REJECTED_LINE: &str = "world relay rejected a second connection";
/// The evidence directory's accepted modes (C9's layout: 0750, or the helper's 0710).
pub const EVIDENCE_MODES: [u32; 2] = [0o750, 0o710];
/// `receipts/`'s exact mode.
pub const RECEIPTS_MODE: u32 = 0o750;
/// A receipt file's exact mode.
pub const RECEIPT_MODE: u32 = 0o440;

const NAME_LEN: usize = "event-000000000000.json".len();

/// Whose files the receipts must be. Natively root and the registered Witness group
/// ([`Owners::ROOT`]); portable tests, which cannot create root-owned files, use
/// [`Owners::current`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owners {
    /// The owning UID (natively 0).
    pub uid: u32,
    /// The owning GID; `None` means the registration's `witness_gid`.
    pub gid: Option<u32>,
}

impl Owners {
    /// Root-owned, group `Registration::witness_gid`: the native contract.
    pub const ROOT: Owners = Owners { uid: 0, gid: None };

    /// The current process's UID and GID: portable tests only.
    pub fn current() -> Owners {
        Owners {
            uid: rustix::process::getuid().as_raw(),
            gid: Some(rustix::process::getgid().as_raw()),
        }
    }

    fn gid_for(&self, registration: &Registration) -> u32 {
        self.gid.unwrap_or(registration.witness_gid)
    }
}

/// The [`Evidence`] reader over the registered evidence directory's descriptor.
pub struct ReceiptDir {
    evidence: OwnedFd,
    owners: Owners,
}

impl ReceiptDir {
    /// Over the opened evidence directory (`O_DIRECTORY`, root-owned, verified by the caller's
    /// trusted walk). `receipts/` is opened relative to it on every verification; files must be
    /// root's and the registered Witness group's ([`Owners::ROOT`]).
    pub fn new(evidence: OwnedFd) -> Self {
        Self { evidence, owners: Owners::ROOT }
    }

    /// As [`ReceiptDir::new`] with explicit owners: portable tests that cannot publish as root.
    pub fn with_owners(evidence: OwnedFd, owners: Owners) -> Self {
        Self { evidence, owners }
    }

    /// Read every receipt now in `receipts/`, in sequence order, each judged on its descriptor:
    /// `(sequence, bytes)`.
    fn read_all(&self, registration: &Registration) -> Result<Vec<(u64, Vec<u8>)>, WitnessError> {
        let gid = self.owners.gid_for(registration);
        let st = fstat(&self.evidence, "the evidence directory")?;
        let mode = st.mode & 0o7777;
        if !FileType::from_raw_mode(st.raw_mode).is_dir() {
            return Err(WitnessError::evidence("the evidence directory is not a directory"));
        }
        if st.uid != self.owners.uid || st.gid != gid {
            return Err(WitnessError::evidence(
                "the evidence directory is not owned by root and the Witness group",
            ));
        }
        if !EVIDENCE_MODES.contains(&mode) {
            return Err(WitnessError::evidence(format!(
                "the evidence directory has mode {mode:04o}, not 0750 or 0710"
            )));
        }
        let receipts = rustix::fs::openat(
            &self.evidence,
            RECEIPTS,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| WitnessError::evidence(format!("opening receipts/: {e}")))?;
        let st = fstat(&receipts, "receipts/")?;
        if !FileType::from_raw_mode(st.raw_mode).is_dir() {
            return Err(WitnessError::evidence("receipts/ is not a directory"));
        }
        if st.uid != self.owners.uid || st.gid != gid {
            return Err(WitnessError::evidence(
                "receipts/ is not owned by root and the Witness group",
            ));
        }
        if st.mode & 0o7777 != RECEIPTS_MODE {
            return Err(WitnessError::evidence(format!(
                "receipts/ has mode {:04o}, not {RECEIPTS_MODE:04o}",
                st.mode & 0o7777
            )));
        }
        let names = list_settled(&receipts)?;
        let mut out = Vec::with_capacity(names.len());
        let mut budget = MAX_CHAIN_BYTES;
        for (expected, (sequence, name)) in names.into_iter().enumerate() {
            if sequence != expected as u64 {
                return Err(WitnessError::evidence(format!(
                    "receipts/ skips sequence {expected}: the chain has a gap"
                )));
            }
            let raw = read_receipt(&receipts, &name, self.owners.uid, gid, &mut budget)?;
            out.push((sequence, raw));
        }
        Ok(out)
    }
}

impl Evidence for ReceiptDir {
    fn verify_receipts(
        &mut self,
        registration: &Registration,
    ) -> Result<EvidenceFacts, WitnessError> {
        let receipts = self.read_all(registration)?;
        verify_chain(receipts.iter().map(|(s, b)| (*s, b.as_slice())), registration)
    }
}

/// What `fstat` tells about a descriptor, in the widths the checks use.
struct Stat {
    raw_mode: rustix::fs::RawMode,
    mode: u32,
    uid: u32,
    gid: u32,
    nlink: u64,
    size: u64,
}

#[allow(clippy::unnecessary_cast)] // the libc widths differ by platform (u16 on macOS)
fn fstat(fd: &impl AsFd, what: &str) -> Result<Stat, WitnessError> {
    let st = rustix::fs::fstat(fd)
        .map_err(|e| WitnessError::evidence(format!("fstat of {what}: {e}")))?;
    Ok(Stat {
        raw_mode: st.st_mode as rustix::fs::RawMode,
        mode: st.st_mode as u32,
        uid: st.st_uid as u32,
        gid: st.st_gid as u32,
        nlink: st.st_nlink as u64,
        size: st.st_size.max(0) as u64,
    })
}

/// The receipt file name of `sequence`.
pub fn receipt_name(sequence: u64) -> String {
    format!("event-{sequence:012}.json")
}

/// `event-%012d.json` → its sequence; anything else is `None`.
fn parse_name(name: &[u8]) -> Option<u64> {
    if name.len() != NAME_LEN || !name.starts_with(b"event-") || !name.ends_with(b".json") {
        return None;
    }
    let digits = &name[6..18];
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// Every entry of `receipts/`, each a well-formed receipt name, sorted by sequence. A foreign
/// entry refuses the chain: the helper publishes nothing else there.
fn list_receipts(receipts: &OwnedFd) -> Result<Vec<(u64, String)>, WitnessError> {
    let dir = rustix::fs::Dir::read_from(receipts)
        .map_err(|e| WitnessError::evidence(format!("listing receipts/: {e}")))?;
    let mut names = Vec::new();
    for entry in dir {
        let entry = entry.map_err(|e| WitnessError::evidence(format!("listing receipts/: {e}")))?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let Some(sequence) = parse_name(name) else {
            return Err(WitnessError::evidence(
                "receipts/ holds an entry that is not a receipt name",
            ));
        };
        if names.len() >= MAX_RECEIPTS {
            return Err(WitnessError::evidence(format!("more than {MAX_RECEIPTS} receipts")));
        }
        names.push((sequence, receipt_name(sequence)));
    }
    names.sort_unstable();
    names.dedup();
    Ok(names)
}

/// How many listings [`list_settled`] takes, at most, and the pause between two.
const LIST_TRIES: u32 = 10;
const LIST_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);

/// The first sequence missing from a sorted listing, if any.
fn first_gap(names: &[(u64, String)]) -> Option<u64> {
    names.iter().enumerate().find(|(i, (seq, _))| *seq != *i as u64).map(|(i, _)| i as u64)
}

/// [`list_receipts`], listed again while the listing has a gap, up to [`LIST_TRIES`] times
/// ([`LIST_PAUSE`] apart). The helper publishes receipts in sequence order while guests are still
/// stopping, and a `readdir` that runs across those renames is no snapshot: ext4 lists in hash
/// order, so a name added behind the read position is missed while a later one is seen (#12:
/// "skips sequence 12316" at 200 agents). A gap that persists is returned as listed, and the
/// caller refuses it: a removed receipt is never filled in.
fn list_settled(receipts: &OwnedFd) -> Result<Vec<(u64, String)>, WitnessError> {
    let mut tries = 1;
    loop {
        let names = list_receipts(receipts)?;
        if first_gap(&names).is_none() || tries >= LIST_TRIES {
            return Ok(names);
        }
        tries += 1;
        std::thread::sleep(LIST_PAUSE);
    }
}

/// Open one receipt relative to `receipts/` (no follow), judge the descriptor and read it whole.
fn read_receipt(
    receipts: &OwnedFd,
    name: &str,
    uid: u32,
    gid: u32,
    budget: &mut u64,
) -> Result<Vec<u8>, WitnessError> {
    let refuse = |why: String| WitnessError::evidence(format!("{name}: {why}"));
    let fd = rustix::fs::openat(
        receipts,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|e| {
        refuse(if e == rustix::io::Errno::LOOP {
            "a symlink is never read as a receipt".to_string()
        } else {
            format!("open: {e}")
        })
    })?;
    let st = fstat(&fd, name)?;
    if !FileType::from_raw_mode(st.raw_mode).is_file() {
        return Err(refuse("not a regular file".into()));
    }
    if st.uid != uid || st.gid != gid {
        return Err(refuse("not owned by root and the Witness group".into()));
    }
    if st.mode & 0o7777 != RECEIPT_MODE {
        return Err(refuse(format!("mode {:04o}, not {RECEIPT_MODE:04o}", st.mode & 0o7777)));
    }
    if st.nlink != 1 {
        return Err(refuse(format!("{} names (hard links): a receipt has one", st.nlink)));
    }
    if st.size > MAX_RECEIPT {
        return Err(refuse(format!("{} bytes, over the {MAX_RECEIPT} byte bound", st.size)));
    }
    let Some(left) = budget.checked_sub(st.size) else {
        return Err(refuse(format!("the chain exceeds its {MAX_CHAIN_BYTES} byte budget")));
    };
    *budget = left;
    let mut file = std::fs::File::from(fd);
    let mut raw = Vec::with_capacity(st.size as usize);
    (&mut file)
        .take(MAX_RECEIPT + 1)
        .read_to_end(&mut raw)
        .map_err(|e| refuse(format!("read: {e}")))?;
    if raw.len() as u64 > MAX_RECEIPT {
        return Err(refuse(format!("over the {MAX_RECEIPT} byte bound")));
    }
    if raw.len() as u64 != st.size {
        return Err(refuse("the file changed while it was read".into()));
    }
    Ok(raw)
}

/// One guest's running bindings while the chain is walked.
struct Guest {
    facts: GuestFacts,
    request_id: RequestId,
    startup: Option<RecipeDigest>,
    last_state: State,
    /// `{"k":"facts","v":2}` seen: the guest's first fact.
    version_seen: bool,
    /// A registered agent guest: parsed with the agent fact rules, never projected as a world.
    agent: bool,
}

impl Guest {
    fn new(status: &openswarm_lifecycle::protocol::Status, agent: bool) -> Self {
        Guest {
            facts: GuestFacts {
                handle: status.handle.clone(),
                recipe: status.recipe.clone(),
                role: status.role,
                startup_verified: false,
                launches_digest: None,
                ready: false,
                done: false,
                survivors: None,
                world: None,
                host_fault: false,
                stop_complete: false,
                stop_receipt_sha256: None,
            },
            request_id: status.request_id.clone(),
            startup: None,
            last_state: status.state,
            version_seen: false,
            agent,
        }
    }

    /// Apply one typed fact of this guest, in receipt order (C6's stream, mirrored by the helper):
    /// `facts` first, `launches` before the world fact, the world fact before `ready`, `survivors`
    /// the single terminal fact.
    fn fact(
        &mut self,
        fact: &RootFact,
        registration: &Registration,
        refuse: &impl Fn(&str) -> WitnessError,
    ) -> Result<(), WitnessError> {
        if self.facts.survivors.is_some() {
            return Err(refuse("a fact after survivors"));
        }
        if self.agent {
            return self.agent_fact(fact, refuse);
        }
        match fact {
            RootFact::World { bundle_sha256, python, sdk_sha256 } => {
                if !self.version_seen {
                    return Err(refuse("a fact before the facts version"));
                }
                return self.world(
                    WorldFact {
                        bundle_sha256: bundle_sha256.clone(),
                        python: python.clone(),
                        sdk_sha256: sdk_sha256.clone(),
                    },
                    registration,
                    refuse,
                );
            }
            RootFact::Facts { v } => {
                if self.version_seen {
                    return Err(refuse("a second facts version"));
                }
                if *v != openswarm_proto::FACTS_VERSION {
                    return Err(refuse("not the facts protocol version"));
                }
                self.version_seen = true;
                return Ok(());
            }
            _ if !self.version_seen => return Err(refuse("a fact before the facts version")),
            // World guests are never templates or restored clones (C11 is agent-only).
            RootFact::Sealed { .. } | RootFact::Restored { .. } | RootFact::Bound { .. } => {
                return Err(refuse("a snapshot fact in a world chain"));
            }
            RootFact::Launches { digest } => {
                if self.facts.launches_digest.is_some() {
                    return Err(refuse("a second launches fact"));
                }
                self.facts.launches_digest = Some(digest.clone());
            }
            RootFact::Ready {} => {
                if self.facts.world.is_none() {
                    return Err(refuse("ready before the world launch fact"));
                }
                if self.facts.ready {
                    return Err(refuse("a second ready fact"));
                }
                self.facts.ready = true;
            }
            RootFact::Done { .. } => self.facts.done = true,
            RootFact::Survivors { n } => {
                if self.facts.world.is_none() {
                    return Err(refuse("survivors before the world launch fact"));
                }
                self.facts.survivors = Some(*n);
            }
            RootFact::Log { line } if line == RELAY_REJECTED_LINE => self.facts.host_fault = true,
            RootFact::Episode { .. } |
            RootFact::Runner { .. } |
            RootFact::Probe { .. } |
            RootFact::Timing { .. } |
            RootFact::Log { .. } => {}
        }
        Ok(())
    }

    /// One fact of a registered agent guest. No world launch fact is demanded (an agent never has
    /// one, and one is refused: an agent is never a world); runner, stdout and every scoring fact
    /// are ignored; the stream shape still holds (version first, single launches, single ready,
    /// survivors terminal). Warm facts (`sealed`, `restored`, `bound`) are refused: this chain is
    /// receipt v1, cold guests only.
    fn agent_fact(
        &mut self,
        fact: &RootFact,
        refuse: &impl Fn(&str) -> WitnessError,
    ) -> Result<(), WitnessError> {
        match fact {
            RootFact::Facts { v } => {
                if self.version_seen {
                    return Err(refuse("a second facts version"));
                }
                if *v != openswarm_proto::FACTS_VERSION {
                    return Err(refuse("not the facts protocol version"));
                }
                self.version_seen = true;
            }
            _ if !self.version_seen => return Err(refuse("a fact before the facts version")),
            RootFact::World { .. } => return Err(refuse("a world launch fact on an agent guest")),
            RootFact::Sealed { .. } | RootFact::Restored { .. } | RootFact::Bound { .. } => {
                return Err(refuse("a snapshot fact on a cold agent guest"));
            }
            RootFact::Launches { digest } => {
                if self.facts.launches_digest.is_some() {
                    return Err(refuse("a second launches fact"));
                }
                self.facts.launches_digest = Some(digest.clone());
            }
            RootFact::Ready {} => {
                if self.facts.launches_digest.is_none() {
                    return Err(refuse("ready before launches"));
                }
                if self.facts.ready {
                    return Err(refuse("a second ready fact"));
                }
                self.facts.ready = true;
            }
            RootFact::Done { .. } => self.facts.done = true,
            RootFact::Survivors { n } => {
                if self.facts.launches_digest.is_none() {
                    return Err(refuse("survivors before launches"));
                }
                self.facts.survivors = Some(*n);
            }
            RootFact::Log { line } if line == RELAY_REJECTED_LINE => self.facts.host_fault = true,
            RootFact::Episode { .. } |
            RootFact::Runner { .. } |
            RootFact::Probe { .. } |
            RootFact::Timing { .. } |
            RootFact::Log { .. } => {}
        }
        Ok(())
    }

    /// Apply the mirrored `Fact::World`: exactly once, after launches, before ready and survivors,
    /// equal to the registration.
    fn world(
        &mut self,
        world: WorldFact,
        registration: &Registration,
        refuse: &impl Fn(&str) -> WitnessError,
    ) -> Result<(), WitnessError> {
        if self.facts.survivors.is_some() {
            return Err(refuse("a fact after survivors"));
        }
        if self.facts.world.is_some() {
            return Err(refuse("a second world launch fact"));
        }
        if self.facts.launches_digest.is_none() {
            return Err(refuse("the world launch fact precedes launches"));
        }
        if self.facts.ready || self.facts.survivors.is_some() {
            return Err(refuse("the world launch fact after ready or survivors"));
        }
        let expected_bundle = registration.bundle_sha256.as_deref().unwrap_or("");
        if world.bundle_sha256 != expected_bundle {
            return Err(refuse(if registration.bundle_sha256.is_none() {
                "a built-in world's launch fact names a bundle"
            } else {
                "the launched bundle is not the registered bundle"
            }));
        }
        if world.python != registration.python_sha256 {
            return Err(refuse("the launched interpreter is not the registered one"));
        }
        if world.sdk_sha256 != registration.sdk_sha256 {
            return Err(refuse("the launched SDK is not the registered one"));
        }
        self.facts.world = Some(world);
        Ok(())
    }
}

/// Verify a receipt chain given as `(sequence, bytes)` in order, against `registration`: the pure
/// half of [`ReceiptDir`] (the directory walk judges the descriptors, this judges the content).
/// The bytes must be exactly the published file, since the stop receipt's digest is taken over
/// them.
pub fn verify_chain<'a>(
    receipts: impl IntoIterator<Item = (u64, &'a [u8])>,
    registration: &Registration,
) -> Result<EvidenceFacts, WitnessError> {
    let mut guests: BTreeMap<Handle, Guest> = BTreeMap::new();
    let mut recipe_handles: BTreeMap<RecipeDigest, Handle> = BTreeMap::new();
    let mut request_handles: BTreeMap<RequestId, Handle> = BTreeMap::new();
    let handle_bound = registration.agent_recipes.len() as u64 + 2;
    let mut count = 0u64;
    for (expected, (sequence, raw)) in receipts.into_iter().enumerate() {
        let at = expected as u64;
        let refuse = |why: &str| WitnessError::evidence(format!("receipt {at}: {why}"));
        if sequence != at {
            return Err(refuse("not the next sequence"));
        }
        if raw.len() as u64 > MAX_RECEIPT {
            return Err(refuse("over the receipt byte bound"));
        }
        let doc = openswarm_json::object(raw).map_err(|_| refuse("not strict JSON"))?;
        let receipt: Receipt = serde_json::from_value(Value::Object(doc))
            .map_err(|_| refuse("not a lifecycle receipt"))?;
        if receipt.protocol != RECEIPT_PROTOCOL {
            return Err(refuse("not the receipt protocol"));
        }
        if receipt.run != registration.run {
            return Err(refuse("another run"));
        }
        if receipt.config != registration.helper_config {
            return Err(refuse("another helper config"));
        }
        if receipt.sequence != at {
            return Err(refuse("the sequence inside does not match the file"));
        }
        let status = &receipt.status;
        // The helper's chain is shared by every guest it owns: live, replay and every
        // registered agent. Each row's recipe names its class; anything else is refused.
        let (role, agent) = if status.recipe == registration.live_recipe {
            (Role::LiveWorld, false)
        } else if status.recipe == registration.replay_recipe {
            (Role::ReplayWorld, false)
        } else if registration.agent_recipes.contains(&status.recipe) {
            (Role::Agent, true)
        } else {
            return Err(refuse("a recipe that is not registered"));
        };
        if status.role != role {
            return Err(refuse("the role does not match the registered recipe"));
        }
        if !guests.contains_key(&status.handle) && guests.len() as u64 >= handle_bound {
            return Err(refuse(
                "more guest handles than registered (agent recipes + live + replay)",
            ));
        }
        // one handle per recipe, world or agent (each registered agent recipe is distinct)
        if let Some(owner) = recipe_handles.get(&status.recipe) &&
            *owner != status.handle
        {
            return Err(refuse("a second handle for one recipe"));
        }
        if let Some(owner) = request_handles.get(&status.request_id) &&
            *owner != status.handle
        {
            return Err(refuse("a second handle for one request"));
        }
        let guest = match guests.get_mut(&status.handle) {
            Some(g) => {
                if g.request_id != status.request_id ||
                    g.facts.recipe != status.recipe ||
                    g.facts.role != status.role
                {
                    return Err(refuse("the handle's request, recipe or role changed"));
                }
                if matches!(g.last_state, State::Stopped | State::Failed) &&
                    status.state != g.last_state &&
                    !(g.last_state == State::Failed && status.state == State::Stopped)
                {
                    return Err(refuse("a terminal guest changed state"));
                }
                g.last_state = status.state;
                g
            }
            None => {
                if status.state != State::Registered && status.state != State::Starting {
                    return Err(refuse("a guest's first receipt is its registration"));
                }
                recipe_handles.insert(status.recipe.clone(), status.handle.clone());
                request_handles.insert(status.request_id.clone(), status.handle.clone());
                guests.entry(status.handle.clone()).or_insert_with(|| Guest::new(status, agent))
            }
        };
        // startup: once per handle, on its first startup receipt, digest-bound
        if let Some(startup) = &receipt.startup {
            if guest.startup.is_some() {
                return Err(refuse("a second startup readback"));
            }
            let digest =
                startup_digest(startup).map_err(|_| refuse("the startup readback is malformed"))?;
            if status.startup.as_ref() != Some(&digest) {
                return Err(refuse("the startup digest does not match the readback"));
            }
            guest.startup = Some(digest);
            guest.facts.startup_verified = true;
        }
        if status.startup != guest.startup {
            return Err(refuse("the status startup digest is not the verified one"));
        }
        if status.state == State::Running && status.startup.is_none() {
            return Err(refuse("running without a startup readback"));
        }
        // facts (C6's stream, mirrored by the helper)
        if let Some(fact) = &receipt.fact {
            guest.fact(fact, registration, &refuse)?;
        }
        // host faults: evidence incomplete or a failed facts stream (no public variant exists)
        if status.failure == Some(Failure::EvidenceIncomplete) || status.facts == FactsState::Failed
        {
            guest.facts.host_fault = true;
        }
        // stop completeness: terminal state, every host readback true, facts stream joined
        if status.state == State::Stopped &&
            status.readback.as_ref().is_some_and(|r| r.complete()) &&
            status.facts == FactsState::Complete &&
            !guest.facts.stop_complete
        {
            guest.facts.stop_complete = true;
            guest.facts.stop_receipt_sha256 = Some(sha256_prefixed(raw));
        }
        count += 1;
    }
    let mut facts = EvidenceFacts { live: None, replay: None, receipts: count, host_faults: 0 };
    // Only the two world guests are projected (the world verdict); agent rows were verified for
    // shape and binding above, but their survivors, stop and faults never gate the world verdict.
    for guest in guests.into_values().filter(|g| !g.agent) {
        if guest.facts.host_fault {
            facts.host_faults += 1;
        }
        let slot = match guest.facts.role {
            Role::LiveWorld => &mut facts.live,
            Role::ReplayWorld => &mut facts.replay,
            Role::Agent => return Err(WitnessError::evidence("an agent guest in a world chain")),
            Role::Template => {
                return Err(WitnessError::evidence("a template guest in a world chain"));
            }
        };
        if slot.replace(guest.facts).is_some() {
            return Err(WitnessError::evidence("two guests of one role"));
        }
    }
    if let (Some(l), Some(r)) = (&facts.live, &facts.replay) &&
        l.handle == r.handle
    {
        return Err(WitnessError::evidence("live and replay share a handle"));
    }
    Ok(facts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gap_is_found_where_it_is() {
        let at = |seqs: &[u64]| -> Vec<(u64, String)> {
            seqs.iter().map(|&n| (n, receipt_name(n))).collect()
        };
        assert_eq!(first_gap(&at(&[])), None);
        assert_eq!(first_gap(&at(&[0, 1, 2])), None);
        assert_eq!(first_gap(&at(&[0, 2, 3])), Some(1));
        assert_eq!(first_gap(&at(&[1])), Some(0));
    }

    #[test]
    fn receipt_names_are_exact() {
        assert_eq!(parse_name(b"event-000000000007.json"), Some(7));
        assert_eq!(receipt_name(7), "event-000000000007.json");
        assert_eq!(parse_name(b"event-00000000007.json"), None);
        assert_eq!(parse_name(b"event-00000000000a.json"), None);
        assert_eq!(parse_name(b"event-000000000007.json.tmp"), None);
        assert_eq!(parse_name(b".tmp-abc"), None);
    }

    #[test]
    fn an_empty_chain_proves_nothing() {
        let r = Registration {
            run: "r".into(),
            helper_config: RecipeDigest::from_bytes([1; 32]),
            live_recipe: RecipeDigest::from_bytes([2; 32]),
            replay_recipe: RecipeDigest::from_bytes([3; 32]),
            agent_recipes: Vec::new(),
            world_sha256: "0".repeat(64),
            bundle_sha256: None,
            sdk_sha256: "1".repeat(64),
            python_sha256: "2".repeat(64),
            witness_gid: 7,
        };
        let f = verify_chain(std::iter::empty(), &r).unwrap();
        assert_eq!(f, EvidenceFacts::default());
        assert!(!f.live_and_replay_handles_distinct());
        let e = verify_chain([(0u64, b"{".as_slice())], &r).unwrap_err();
        assert!(matches!(e, WitnessError::Evidence { .. }), "{e}");
    }
}
