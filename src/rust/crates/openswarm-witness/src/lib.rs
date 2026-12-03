//! openswarm-witness: the independent history and replay-verification service of a native run
//! (`src/docs/RUST_WORLD_GUESTS.md` §3d, `RUST_SERVICE_COMPOSITION.md` "Witness").
//!
//! On the native profile the world server applies nothing the Witness has not made durable. The
//! Witness runs as its own unix user beside the edge, the gateway and the world server, owns the
//! authoritative `inputs.jsonl`, `events.jsonl` and `world-transcript.jsonl`, and after the seal
//! verifies a fresh replay through a second guest. It calls `openswarm-record` for safe reads,
//! strict validation and durable publication, `openswarm-engine` and `openswarm-world-transport`
//! for the replay, `openswarm-lifecycle` for root's receipt types and `openswarm-service-auth` for
//! every peer. The world server is its client, through [`openswarm_world_guest::WitnessExchange`]
//! and [`openswarm_world::access::WitnessInputLog`]; this crate imports the world guest, never
//! the reverse. `openswarm-witness` is the standalone binary.
//!
//! ```text
//!   world server ──input──► journal: append, fsync ──► ack {seq, sha256} ──► the engine applies it
//!                ──begin (request sha256) / complete (answer, effects)──► transcript
//!                ──event──► journal ──ack──►          ──seal──► state: sealed
//!   replay slot ──► replay::verify (a fresh Engine over the sealed inputs) ──► match?
//!   root receipts (evidence/, 0440, root:witness) ──evidence::verify_chain──► both guests ran as
//!     registered and stopped completely ──► world-verdict.json
//! ```
//!
//! [`proto`] is `openswarm.witness.v1` on the wire ([`PROTOCOL`]: a length prefix and one strict
//! JSON object per connection, every verb within its bound, [`proto::Request`] and
//! [`proto::Reply`]); [`state::Witness`] the state machine every verb goes through
//! ([`state::Witness::handle`], the states in [`State`]); [`journal::RunJournal`] the run directory
//! as the Witness writes it ([`Journal`] is its seam); [`replay::verify`] the independent replay
//! over a [`replay::StreamWorld`]; [`evidence::ReceiptDir`] and [`evidence::verify_chain`] the
//! receipt chain ([`Evidence`] is its seam); [`serve::serve`] the per-role listeners
//! ([`WitnessListeners`], [`Peers`]) and every connection task; [`client::WitnessClient`] the
//! world side. The verdict is [`Verdict`] under [`VERDICT_SCHEMA`]; the pinned engine config is
//! [`PinnedConfig`], at most [`MAX_CONFIG`] bytes; every request has the [`DEADLINE`]; every
//! refusal is a [`WitnessError`] that carries no record bytes.
//!
//! Trust and invariants. Authentication is the kernel peer UID on every socket plus the root-owned
//! registration; the Witness holds no secret and signs nothing. An acknowledgment names exactly the
//! bytes fsynced, so the world server can refuse a mismatch. The state machine moves one way
//! (`recording → sealed → replaying → replayed → accepted | failed`) and poisons itself on the
//! first refused mutating verb; read verbs never mutate. Receipts are read through the registered
//! evidence descriptor only and judged on the opened descriptor (uid 0, gid witness, mode 0440, one
//! link, bounded), and a verdict is published only once they prove both guests ran as registered
//! and were stopped. Every frame is bounded before it is parsed; the replay reads the record with
//! the same safe reads and validators as `openswarm replay`, with no second parser.
#![warn(missing_docs)]

pub mod client;
pub mod evidence;
pub mod journal;
pub mod proto;
pub mod replay;
pub mod serve;
pub mod state;

use std::{path::PathBuf, time::Duration};

use openswarm_lifecycle::protocol::{Handle, RecipeDigest, Role};
use openswarm_proto::{canonical, Event, Input};
use openswarm_record::{replay::FirstMismatch, RecordError};
use openswarm_service_auth::{AuthError, ExpectedPeer, NativeRoleUids, ServiceRole};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

pub use openswarm_world::Ack;

/// The protocol every frame names.
pub const PROTOCOL: &str = "openswarm.witness.v1";
/// The verdict document's schema.
pub const VERDICT_SCHEMA: &str = "openswarm.world-verdict.v1";
/// The initial, read and write deadline of one request.
pub const DEADLINE: Duration = Duration::from_secs(5);
/// The largest pinned engine config accepted (as C10's `MAX_CONFIG`).
pub const MAX_CONFIG: usize = 1 << 20;
/// The guest-profile transcript file.
pub const TRANSCRIPT: &str = "world-transcript.jsonl";
/// The verdict file.
pub const VERDICT: &str = "world-verdict.json";

/// Why the Witness refused, or could not do, something. Messages carry no record bytes.
#[derive(Debug, Error)]
pub enum WitnessError {
    /// A request was refused; the Witness is poisoned afterwards for every mutating verb.
    #[error("{verb} refused: {why}")]
    Refused {
        /// The verb.
        verb: &'static str,
        /// Why.
        why: String,
    },
    /// A sequence counter (`seq`, `call`, `n`) is not the previous one plus one.
    #[error("{kind} out of order: expected {expected}, got {got}")]
    OutOfOrder {
        /// `seq`, `call` or `n`.
        kind: &'static str,
        /// What was expected.
        expected: u64,
        /// What came.
        got: u64,
    },
    /// Writing or publishing a record file failed.
    #[error("storage: {0}")]
    Storage(#[from] RecordError),
    /// Root's receipts do not prove what a verdict needs.
    #[error("evidence: {why}")]
    Evidence {
        /// Why.
        why: String,
    },
    /// The replay could not run or was refused (a mismatch is `RecordError::Mismatch`).
    #[error("replay: {0}")]
    Replay(RecordError),
    /// A peer check or role map refused.
    #[error(transparent)]
    Auth(#[from] AuthError),
    /// A frame was malformed, oversized, late or not strict JSON.
    #[error("frame: {why}")]
    Frame {
        /// Why.
        why: String,
    },
}

impl WitnessError {
    /// A refusal of `verb`.
    pub fn refused(verb: &'static str, why: impl Into<String>) -> Self {
        Self::Refused { verb, why: why.into() }
    }

    /// A frame fault.
    pub fn frame(why: impl Into<String>) -> Self {
        Self::Frame { why: why.into() }
    }

    /// An evidence fault.
    pub fn evidence(why: impl Into<String>) -> Self {
        Self::Evidence { why: why.into() }
    }
}

/// `sha256:<hex>` of `bytes`.
pub fn sha256_prefixed(bytes: &[u8]) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

/// Lowercase hex SHA-256 of `bytes` (no prefix).
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The pinned expanded engine config, bound to the registered deployment's spec digest. The
/// Witness writes `config.json` from it and refuses a `hello` whose `config` differs from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedConfig {
    /// The root-registered spec digest (64 lowercase hex characters).
    pub spec_sha256: String,
    /// The engine config as registered: a JSON object of at most [`MAX_CONFIG`] canonical bytes.
    pub engine_config: Map<String, Value>,
}

impl PinnedConfig {
    /// Validate: an object, bounded, a well-formed spec digest.
    pub fn new(spec_sha256: String, engine_config: Value) -> Result<Self, WitnessError> {
        if spec_sha256.len() != 64 ||
            !spec_sha256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(WitnessError::refused(
                "config",
                "spec_sha256 is 64 lowercase hex characters",
            ));
        }
        let Value::Object(engine_config) = engine_config else {
            return Err(WitnessError::refused(
                "config",
                "the pinned engine config is a JSON object",
            ));
        };
        if canonical(&Value::Object(engine_config.clone())).len() > MAX_CONFIG {
            return Err(WitnessError::refused(
                "config",
                format!("the pinned engine config exceeds {MAX_CONFIG} bytes"),
            ));
        }
        Ok(Self { spec_sha256, engine_config })
    }

    /// The canonical bytes of the pinned config (what `config_sha256` digests).
    pub fn canonical(&self) -> String {
        canonical(&Value::Object(self.engine_config.clone()))
    }

    /// Lowercase hex SHA-256 of the canonical pinned config.
    pub fn config_sha256(&self) -> String {
        sha256_hex(self.canonical().as_bytes())
    }

    /// The `config` a `hello` must carry: the engine's expanded form of the pinned config,
    /// canonical (`Engine::new` passes `expand(config)` to `World::hello`).
    pub fn hello_config_canonical(&self) -> Result<String, WitnessError> {
        let expanded = openswarm_engine::expand(&Value::Object(self.engine_config.clone()))
            .map_err(|e| WitnessError::refused("config", e.to_string()))?;
        Ok(canonical(&Value::Object(expanded)))
    }

    /// `config.json`: the pinned config plus the record format declaration, one line.
    pub fn config_json_bytes(&self) -> Vec<u8> {
        let mut doc = self.engine_config.clone();
        doc.insert("recordFormat".into(), openswarm_record::format::declaration());
        let mut text = canonical(&Value::Object(doc)).into_bytes();
        text.push(b'\n');
        text
    }
}

/// Where the Witness is in a run's life.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum State {
    /// Accepting inputs, calls and events from the world server.
    Recording,
    /// `seal` acknowledged; waiting for the replay guest's stream.
    Sealed,
    /// The fresh engine is being fed the sealed inputs.
    Replaying,
    /// The replay ran; its outcome.
    Replayed {
        /// Every event and the final state matched.
        #[serde(rename = "match")]
        matched: bool,
    },
    /// The verdict is published.
    Accepted,
    /// The run failed: a mismatch or incomplete evidence. Terminal.
    Failed {
        /// Why.
        why: String,
    },
    /// A refused request poisoned the Witness. Terminal; every later mutating request is refused.
    Poisoned {
        /// The first refusal.
        why: String,
    },
}

impl State {
    /// The short name (`recording`, `sealed`, ...).
    pub fn name(&self) -> &'static str {
        match self {
            State::Recording => "recording",
            State::Sealed => "sealed",
            State::Replaying => "replaying",
            State::Replayed { .. } => "replayed",
            State::Accepted => "accepted",
            State::Failed { .. } => "failed",
            State::Poisoned { .. } => "poisoned",
        }
    }
}

/// One guest as the verdict names it, from root's receipts only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestIdentity {
    /// The root-issued VM handle.
    pub handle: Handle,
    /// The registered recipe digest.
    pub recipe: RecipeDigest,
    /// Root's `survivors` count (0 for an accepted run).
    pub survivors: u64,
    /// `sha256:<hex>` of the receipt that carries the complete stop readback.
    pub stop_receipt_sha256: String,
}

/// `world-verdict.json` (`openswarm.world-verdict.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verdict {
    /// [`VERDICT_SCHEMA`].
    pub schema: String,
    /// Every event and the final state matched.
    #[serde(rename = "match")]
    pub matched: bool,
    /// `sha256:<hex>` of the sealed `inputs.jsonl`.
    pub inputs_sha256: String,
    /// `sha256:<hex>` of the sealed `events.jsonl`.
    pub events_sha256: String,
    /// `sha256:<hex>` of the sealed `final.json`.
    pub final_sha256: String,
    /// The world's registered digest (bundle sha256 or image digest), 64 lowercase hex characters.
    pub world_sha256: String,
    /// The registered spec digest.
    pub spec_sha256: String,
    /// The live guest.
    pub live: GuestIdentity,
    /// The replay guest.
    pub replay: GuestIdentity,
    /// Where the replay first differed, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_mismatch: Option<FirstMismatch>,
}

/// What the coordinator gets from `status`. (The flattened state keeps serde from denying unknown
/// fields here; the enclosing reply envelope is strict.)
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// The state.
    #[serde(flatten)]
    pub state: State,
    /// Inputs acknowledged so far.
    pub inputs: u64,
    /// Events acknowledged so far.
    pub events: u64,
    /// World calls completed so far.
    pub calls: u64,
}

/// What `seal` answers once `final.json` is durable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sealed {
    /// Inputs recorded.
    pub inputs: u64,
    /// Events recorded.
    pub events: u64,
    /// World calls recorded.
    pub calls: u64,
    /// `sha256:<hex>` of `inputs.jsonl`.
    pub inputs_sha256: String,
    /// `sha256:<hex>` of `events.jsonl`.
    pub events_sha256: String,
    /// `sha256:<hex>` of `final.json`.
    pub final_sha256: String,
}

/// The ack of one `event`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventAck {
    /// The event's `n`.
    pub n: u64,
    /// `sha256:<hex>` of canonical(event) + LF, exactly the line fsynced.
    pub event_sha256: String,
}

/// One completed world call as `world-transcript.jsonl` records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptEntry {
    /// The call number, from 1.
    pub call: u64,
    /// The input the call belongs to.
    pub seq: u64,
    /// The world operation (`hello`, `act`, ...).
    pub op: String,
    /// Lowercase hex SHA-256 of the canonical request.
    pub request_sha256: String,
    /// Lowercase hex SHA-256 of the canonical answer.
    pub answer_sha256: String,
    /// Lowercase hex SHA-256 of the canonical validated effects.
    pub effects_sha256: String,
    /// How many effects.
    pub effects: u64,
}

/// Counters of what is durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    /// Inputs.
    pub inputs: u64,
    /// Events.
    pub events: u64,
    /// Completed calls.
    pub calls: u64,
    /// Completed checkpoint barriers.
    pub barriers: u64,
}

/// The durable record of one run: every method returns only after its bytes are fsynced, and the
/// acknowledgment it returns is computed over exactly the bytes it fsynced. Implemented by
/// [`journal::RunJournal`]; tests inject failures through other implementations.
pub trait Journal: Send {
    /// The run directory the record is written into.
    fn run_dir(&self) -> &std::path::Path;
    /// Append one input line (canonical JSON + LF) to `inputs.jsonl`, fsync, answer `seq` and the
    /// `sha256:<hex>` of that line (what `WitnessJournal` checks).
    fn append_input(&mut self, input: &Input) -> Result<Ack, WitnessError>;
    /// Append one event line to `events.jsonl`, fsync, answer `n` and its line digest.
    fn append_event(&mut self, event: &Event) -> Result<EventAck, WitnessError>;
    /// Append consecutive events, fsync once, answer the last `n` and the digest over all their
    /// lines. The default appends them one at a time (one fsync each).
    fn append_events(&mut self, events: &[Event]) -> Result<EventAck, WitnessError> {
        let mut all = Sha256::new();
        let mut n = 0;
        for event in events {
            let line = journal::canonical_line(event)?;
            self.append_event(event)?;
            all.update(&line);
            n = event.n;
        }
        Ok(EventAck { n, event_sha256: format!("sha256:{}", hex::encode(all.finalize())) })
    }
    /// Append one completed call to `world-transcript.jsonl`, fsync.
    fn append_transcript(&mut self, entry: &TranscriptEntry) -> Result<(), WitnessError>;
    /// Record a completed checkpoint barrier durably (`checkpoints/barrier-<n>.json`).
    fn append_barrier(&mut self, head: &proto::FrozenHead) -> Result<(), WitnessError>;
    /// Publish `final.json` (temporary, fsync, rename, directory fsync), fsync both logs and the
    /// transcript, and answer the sealed digests.
    fn seal(&mut self, final_document: &Value, close_reason: &str) -> Result<Sealed, WitnessError>;
    /// Publish `world-verdict.json` and `replay.json` the same way.
    fn publish_verdict(
        &mut self,
        verdict: &Verdict,
        replay: &openswarm_record::replay::Verdict,
    ) -> Result<(), WitnessError>;
    /// What is durable so far.
    fn counts(&self) -> Counts;
    /// The committed bytes of `inputs.jsonl` (`true`) or `events.jsonl` (`false`) from `offset`,
    /// at most `max` bytes, cut at a frame boundary: the observer's `page`.
    fn committed(&self, inputs: bool, offset: u64, max: usize) -> Result<Vec<u8>, WitnessError>;
}

/// What registration says about this run's two world guests. Supplied by the composition from the
/// root-owned deployment descriptor; never learned from a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// The run id (`Receipt.run`).
    pub run: String,
    /// The helper config digest every receipt is bound to (`Receipt.config`).
    pub helper_config: RecipeDigest,
    /// The live world recipe.
    pub live_recipe: RecipeDigest,
    /// The replay world recipe.
    pub replay_recipe: RecipeDigest,
    /// Every registered AGENT recipe digest (distinct, never a world recipe; may be empty), each
    /// one agent guest's. The helper's receipt chain is shared by every guest it owns, so agent
    /// rows appear in it; a row whose recipe is none of live, replay or one of these is refused,
    /// and the chain holds at most `agent_recipes.len() + 2` distinct handles.
    pub agent_recipes: Vec<RecipeDigest>,
    /// The world's registered digest (bundle sha256 or image digest), 64 lowercase hex characters.
    pub world_sha256: String,
    /// The registered bundle digest a custom world's `Fact::World.bundle_sha256` must equal;
    /// `None` for a registered built-in world (the fact's `bundle_sha256` is then empty).
    pub bundle_sha256: Option<String>,
    /// The registered recipe setting `sdk_sha256` the `Fact::World.sdk_sha256` must equal.
    pub sdk_sha256: String,
    /// The registered interpreter executable digest the `Fact::World.python` must equal.
    pub python_sha256: String,
    /// The Witness's group, which receipts are published to.
    pub witness_gid: u32,
}

/// The world launch fact root's init emitted, as the helper mirrors it into a receipt (C6's
/// `Fact::World { bundle_sha256, python, sdk_sha256 }`); a typed projection, never the schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldFact {
    /// The bundle's sha256 (or the image digest for a built-in world).
    pub bundle_sha256: String,
    /// The interpreter identity.
    pub python: String,
    /// The SDK wheel sha256.
    pub sdk_sha256: String,
}

/// What root's receipts prove about one guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuestFacts {
    /// The handle.
    pub handle: Handle,
    /// The recipe.
    pub recipe: RecipeDigest,
    /// The role.
    pub role: Role,
    /// The first startup receipt's readback digest matched `Status.startup`.
    pub startup_verified: bool,
    /// `{"k":"launches"}` digest, when seen.
    pub launches_digest: Option<String>,
    /// `{"k":"ready"}` seen.
    pub ready: bool,
    /// `{"k":"done"}` seen.
    pub done: bool,
    /// `{"k":"survivors","n":..}`, when seen.
    pub survivors: Option<u64>,
    /// The mirrored `Fact::World` (bundle sha256, interpreter identity, SDK sha256), when seen.
    pub world: Option<WorldFact>,
    /// A retained root host fault (a second relay connection, a cancelled VM): no clean verdict.
    pub host_fault: bool,
    /// `State::Stopped` with a complete `HostReadback`.
    pub stop_complete: bool,
    /// `sha256:<hex>` of the receipt that carries the complete stop readback.
    pub stop_receipt_sha256: Option<String>,
}

/// What the evidence directory proves, for the verdict.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EvidenceFacts {
    /// The live guest, once it has a receipt.
    pub live: Option<GuestFacts>,
    /// The replay guest, once it has a receipt.
    pub replay: Option<GuestFacts>,
    /// Receipts verified.
    pub receipts: u64,
    /// Any retained host fault in the chain (either guest): no clean verdict is possible.
    pub host_faults: u64,
}

impl EvidenceFacts {
    /// Both guests present, distinct handles, roles `LiveWorld` and `ReplayWorld`.
    pub fn live_and_replay_handles_distinct(&self) -> bool {
        match (&self.live, &self.replay) {
            (Some(l), Some(r)) => {
                l.handle != r.handle && l.role == Role::LiveWorld && r.role == Role::ReplayWorld
            }
            _ => false,
        }
    }

    /// Both guests reported `survivors: 0`.
    pub fn survivors_zero(&self) -> bool {
        [&self.live, &self.replay]
            .iter()
            .all(|g| g.as_ref().is_some_and(|g| g.survivors == Some(0)))
    }

    /// Both guests are stopped with a complete host readback.
    pub fn stop_complete(&self) -> bool {
        [&self.live, &self.replay].iter().all(|g| g.as_ref().is_some_and(|g| g.stop_complete))
    }

    /// Both guests' startup receipts verified.
    pub fn startup_verified(&self) -> bool {
        [&self.live, &self.replay].iter().all(|g| g.as_ref().is_some_and(|g| g.startup_verified))
    }

    /// No host fault anywhere in the receipt chain.
    pub fn no_host_fault(&self) -> bool {
        self.host_faults == 0 &&
            [&self.live, &self.replay].iter().all(|g| g.as_ref().is_none_or(|g| !g.host_fault))
    }

    /// The guest of `role` is `ready`.
    pub fn ready(&self, role: Role) -> bool {
        let g = if role == Role::LiveWorld { &self.live } else { &self.replay };
        g.as_ref().is_some_and(|g| g.ready)
    }
}

/// Reads root's immutable receipts and answers typed facts; never coordinator JSON. Implemented by
/// [`evidence::ReceiptDir`].
pub trait Evidence: Send {
    /// Verify every receipt now in the evidence directory against `registration` (ancestry through
    /// the registered descriptor, owner, group, mode, link count, schema, bindings, startup digest,
    /// sequence) and answer what they prove. Any failing receipt is `WitnessError::Evidence`.
    fn verify_receipts(
        &mut self,
        registration: &Registration,
    ) -> Result<EvidenceFacts, WitnessError>;
}

/// Who connected, decided by the listener's peer check before any byte was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// The registered world server UID.
    World,
    /// The registered coordinator UID.
    Coordinator,
    /// The registered observer UID (read-only).
    Observer,
}

/// The kernel peer each socket expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peers {
    /// On the world socket.
    pub world: ExpectedPeer,
    /// On the coordinator socket.
    pub coordinator: ExpectedPeer,
    /// On the observer socket.
    pub observer: ExpectedPeer,
    /// On the replay slot: the root helper relay.
    pub relay: ExpectedPeer,
}

impl Peers {
    /// The native peers from the registered role map (Linux only).
    pub fn native(roles: &NativeRoleUids) -> Result<Self, AuthError> {
        Ok(Self {
            world: roles.expected(ServiceRole::World)?,
            coordinator: roles.expected(ServiceRole::Coordinator)?,
            observer: roles.expected(ServiceRole::Observer)?,
            relay: ExpectedPeer::native_helper()?,
        })
    }

    /// Every peer is the current UID: portable contract tests only. Call inside a Tokio runtime.
    pub fn development_current() -> Result<Self, AuthError> {
        let me = ExpectedPeer::development_current()?;
        Ok(Self { world: me, coordinator: me, observer: me, relay: me })
    }
}

/// One role's endpoint: the socket path the Witness binds and how many connections it serves at
/// once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleEndpoint {
    /// The socket path (bound by this process as the Witness UID; never a passed descriptor).
    pub socket: PathBuf,
    /// Connections served at once; further ones wait in the kernel backlog.
    pub budget: usize,
}

/// The four sockets of one Witness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WitnessListeners {
    /// `input`, `begin`, `complete`, `event`, `checkpoint_complete`, `seal`.
    pub world: RoleEndpoint,
    /// `status`, `verdict`; its capacity is reserved before any world frame is parsed.
    pub coordinator: RoleEndpoint,
    /// `head`, `page`.
    pub observer: RoleEndpoint,
    /// The `world-replay` slot: one relayed connection, the replay guest's stream.
    pub replay_slot: RoleEndpoint,
}

impl WitnessListeners {
    /// The default budgets (8 connections in all, one reserved for the coordinator) under `dir`.
    pub fn in_dir(dir: &std::path::Path) -> Self {
        Self {
            world: RoleEndpoint { socket: dir.join("witness-world.sock"), budget: 5 },
            coordinator: RoleEndpoint { socket: dir.join("witness-coordinator.sock"), budget: 1 },
            observer: RoleEndpoint { socket: dir.join("witness-observer.sock"), budget: 1 },
            replay_slot: RoleEndpoint { socket: dir.join("world-replay.sock"), budget: 1 },
        }
    }
}
