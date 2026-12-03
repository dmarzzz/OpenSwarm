//! Versioned private evidence and bounded caller-owned adapters.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use openswarm_engine::World;
use openswarm_record::format::RecordFormat;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// A refusal contains no private document, world payload or caller-supplied text.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Malformed or unsupported evidence.
    #[error("invalid recovery format")]
    Format,
    /// A caller-pinned identity does not match.
    #[error("foreign recovery identity")]
    Identity,
    /// A hard or caller-lowered bound was exceeded.
    #[error("recovery bound exceeded")]
    Bounds,
    /// The source could not serve the frozen prefix.
    #[error("committed source unavailable")]
    Source,
    /// A fresh caller-provided verifier is unavailable.
    #[error("fresh verification world unavailable")]
    World,
    /// Replaying the exact prefix did not match all evidence.
    #[error("committed prefix replay mismatch")]
    Replay,
    /// Ownership, permissions, links, file kinds or lock admission failed.
    #[error("unsafe replica storage")]
    Storage,
    /// A filesystem barrier failed before checkpoint publication.
    #[error("replica durability failure at {operation}")]
    Durability {
        /// Fixed operation label, never a private path or payload.
        operation: &'static str,
        /// Underlying operating-system error.
        #[source]
        source: std::io::Error,
    },
    /// Rename succeeded, but a later barrier failed or the caller cancelled/expired.
    /// Drop the handle and restore to determine which checkpoint survived.
    #[error("replica publication outcome uncertain; restore required")]
    UncertainPublication,
    /// Caller requested cancellation.
    #[error("recovery cancelled")]
    Cancelled,
    /// The caller's absolute deadline expired.
    #[error("recovery deadline expired")]
    Deadline,
    /// An earlier operation failed; drop the handle and explicitly restore.
    #[error("replica requires restore")]
    Poisoned,
}

/// One shared deadline/cancellation budget. Blocking adapters must enforce it too.
pub struct Context<'a> {
    /// Absolute operation deadline.
    pub deadline: Instant,
    /// Caller-owned cancellation flag.
    pub cancelled: &'a AtomicBool,
}
impl Context<'_> {
    /// Refuse cancelled or expired work without starting the next operation.
    pub fn check(&self) -> Result<(), Error> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(Error::Deadline);
        }
        Ok(())
    }
}

/// Fixed upper bounds; callers may only lower them.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Maximum page and complete frame size.
    pub page_bytes: u64,
    /// Maximum configuration document size.
    pub config_bytes: u64,
    /// Maximum sealed final document size.
    pub final_bytes: u64,
    /// Maximum checkpoint or frozen-head response size.
    pub checkpoint_bytes: u64,
    /// Maximum number of published checkpoints.
    pub checkpoints: u64,
    /// Maximum input count.
    pub inputs: u64,
    /// Maximum event count.
    pub events: u64,
    /// Maximum aggregate bytes including pending evidence.
    pub disk_bytes: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            page_bytes: 192 << 10,
            config_bytes: 1 << 20,
            final_bytes: 1 << 20,
            checkpoint_bytes: 8 << 20,
            checkpoints: 1024,
            inputs: 100_000,
            events: 1_000_000,
            disk_bytes: 64 << 20,
        }
    }
}
impl Limits {
    pub(crate) fn validate(self) -> Result<Self, Error> {
        let h = Self::default();
        let values = [
            (self.page_bytes, h.page_bytes),
            (self.config_bytes, h.config_bytes),
            (self.final_bytes, h.final_bytes),
            (self.checkpoint_bytes, h.checkpoint_bytes),
            (self.checkpoints, h.checkpoints),
            (self.inputs, h.inputs),
            (self.events, h.events),
            (self.disk_bytes, h.disk_bytes),
        ];
        if values.iter().any(|(n, max)| *n == 0 || n > max) {
            return Err(Error::Bounds);
        }
        Ok(self)
    }
}

/// SHA-256 of the supplied exact bytes.
pub fn digest(raw: &[u8]) -> String {
    hex::encode(Sha256::digest(raw))
}

/// Canonical JSON document/frame bytes including its terminal LF.
pub fn canonical_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, Error> {
    let value = serde_json::to_value(value).map_err(|_| Error::Format)?;
    let mut raw = openswarm_proto::canonical(&value).into_bytes();
    raw.push(b'\n');
    Ok(raw)
}
pub(crate) fn valid_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub(crate) fn decode<T: serde::de::DeserializeOwned + Serialize>(raw: &[u8]) -> Result<T, Error> {
    let value = openswarm_record::strict::parse(raw).map_err(|_| Error::Format)?;
    let item: T = serde_json::from_value(value).map_err(|_| Error::Format)?;
    if canonical_bytes(&item)? != raw {
        return Err(Error::Format);
    }
    Ok(item)
}

/// Identities supplied out-of-band by the trusted caller, never adopted from a reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pins {
    /// Registered source identity.
    pub source_id: String,
    /// Registered run specification digest.
    pub spec_sha256: String,
    /// Exact pinned configuration bytes digest.
    pub config_sha256: String,
    /// Registered world bundle or source digest.
    pub world_sha256: String,
}
impl Pins {
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if [&self.source_id, &self.spec_sha256, &self.config_sha256, &self.world_sha256]
            .into_iter()
            .all(|d| valid_digest(d))
        {
            Ok(())
        } else {
            Err(Error::Format)
        }
    }
}

/// Exact committed stream extent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Extent {
    /// Byte length including LF terminators.
    pub bytes: u64,
    /// Frame count.
    pub count: u64,
    /// Digest over the exact prefix bytes.
    pub sha256: String,
}
impl Extent {
    /// Describe already canonical, newline-terminated bytes; readers still validate their shape.
    pub fn from_bytes(raw: &[u8]) -> Self {
        Self {
            bytes: raw.len() as u64,
            count: raw.iter().filter(|b| **b == b'\n').count() as u64,
            sha256: digest(raw),
        }
    }
}

/// A frozen, completed-transition declaration, not a write acknowledgment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Head {
    /// Must be `openswarm.replica-head.v1`.
    pub schema: String,
    /// Must be `openswarm-run/1`.
    pub record_format: RecordFormat,
    /// Registered source.
    pub source_id: String,
    /// Pinned run specification digest.
    pub spec_sha256: String,
    /// Pinned exact configuration digest.
    pub config_sha256: String,
    /// Pinned world digest.
    pub world_sha256: String,
    /// Last completed transition time on the input clock axis.
    pub through_t: i64,
    /// Published inputs only: concatenated canonical input frames plus LF, exactly the bytes
    /// whose individual SHA-256 values the authoritative per-input ACKs committed.
    pub inputs: Extent,
    /// Published events only.
    pub events: Extent,
    /// Canonical projection digest.
    pub materialized_sha256: String,
}
impl Head {
    /// Hash all head fields, including time, events, pins and record format.
    pub fn sha256(&self) -> Result<String, Error> {
        Ok(digest(&canonical_bytes(self)?))
    }
    pub(crate) fn validate(&self, pins: &Pins, limits: Limits) -> Result<(), Error> {
        if self.schema != "openswarm.replica-head.v1" ||
            self.record_format != RecordFormat::current() ||
            self.through_t < 0 ||
            !valid_digest(&self.materialized_sha256)
        {
            return Err(Error::Format);
        }
        if self.source_id != pins.source_id ||
            self.spec_sha256 != pins.spec_sha256 ||
            self.config_sha256 != pins.config_sha256 ||
            self.world_sha256 != pins.world_sha256
        {
            return Err(Error::Identity);
        }
        for (e, max) in [(&self.inputs, limits.inputs), (&self.events, limits.events)] {
            if !valid_digest(&e.sha256) ||
                (e.bytes == 0) != (e.count == 0) ||
                (e.bytes == 0 && e.sha256 != digest(b""))
            {
                return Err(Error::Format);
            }
            if e.bytes > limits.disk_bytes || e.count > max || e.count > e.bytes {
                return Err(Error::Bounds);
            }
        }
        self.inputs
            .bytes
            .checked_add(self.events.bytes)
            .filter(|b| *b <= limits.disk_bytes)
            .ok_or(Error::Bounds)?;
        Ok(())
    }
}

/// Scalar engine progress, plus an already sealed final document only when closed.
/// Debug intentionally omits the private final document.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Projection {
    /// `waiting`, `open` or `closed`.
    pub state: String,
    /// Accepted input count.
    pub seq: u64,
    /// Event cursor.
    pub cursor: u64,
    /// Engine-relative time.
    pub now: i64,
    /// Opening time on the input clock axis.
    pub opened: Option<i64>,
    /// Next timer on the input clock axis.
    pub next_timer: Option<i64>,
    /// Already sealed final document, null before closure.
    #[serde(rename = "final")]
    pub final_document: Option<Value>,
}
impl std::fmt::Debug for Projection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Projection")
            .field("seq", &self.seq)
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

/// A source declaration that must be verified by replay before accepting it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenHead {
    /// Digest-bound completed prefix.
    pub head: Head,
    /// Producer's projection, independently replayed by the replica.
    pub materialized: Projection,
}
impl FrozenHead {
    /// Decode bounded strict canonical bytes, rejecting duplicate/unknown fields before acceptance.
    pub fn from_bytes(raw: &[u8], pins: &Pins, limits: Limits) -> Result<Self, Error> {
        let limits = limits.validate()?;
        if raw.len() as u64 > limits.checkpoint_bytes {
            return Err(Error::Bounds);
        }
        let value: Self = decode(raw)?;
        value.validate(pins, limits)?;
        Ok(value)
    }

    /// Check format, bounds, caller pins and projection commitment without claiming replay success.
    pub fn validate(&self, pins: &Pins, limits: Limits) -> Result<(), Error> {
        let limits = limits.validate()?;
        pins.validate()?;
        self.head.validate(pins, limits)?;
        let p = &self.materialized;
        if !matches!(p.state.as_str(), "waiting" | "open" | "closed") ||
            p.now < 0 ||
            p.opened.is_some_and(|v| v < 0) ||
            p.next_timer.is_some_and(|v| v < 0) ||
            (p.state == "closed") != p.final_document.is_some() ||
            p.seq != self.head.inputs.count ||
            p.cursor != self.head.events.count ||
            digest(&canonical_bytes(p)?) != self.head.materialized_sha256
        {
            return Err(Error::Format);
        }
        if canonical_bytes(self)?.len() as u64 > limits.checkpoint_bytes {
            return Err(Error::Bounds);
        }
        if let Some(value) = &p.final_document {
            if !value.is_object() {
                return Err(Error::Format);
            }
            if canonical_bytes(value)?.len() as u64 > limits.final_bytes {
                return Err(Error::Bounds);
            }
        }
        Ok(())
    }
}

/// Read-only input/event stream selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// Accepted input frames.
    Inputs,
    /// Resulting event frames.
    Events,
}
/// Request exactly one frozen prefix page.
#[derive(Debug, Clone)]
pub struct PageRequest {
    /// Caller-pinned source.
    pub source_id: String,
    /// Frozen head digest, unchanged for this entire sync.
    pub head_sha256: String,
    /// Stream requested.
    pub stream: Stream,
    /// Exact next byte offset.
    pub offset: u64,
    /// Upper bound on returned complete-frame bytes.
    pub max_bytes: u64,
}
/// One page. Debug omits its private bytes.
pub struct Page {
    /// Source identity.
    pub source_id: String,
    /// Frozen head identity.
    pub head_sha256: String,
    /// Stream served.
    pub stream: Stream,
    /// Start offset.
    pub offset: u64,
    /// Start plus data length.
    pub next: u64,
    /// Complete canonical LF-terminated frames.
    pub data: Vec<u8>,
}
/// A bounded read capability. Native adapters must authenticate the Witness peer.
pub trait CommittedSource {
    /// Freeze only a published completed transition. Never publishes a write.
    fn head(&mut self, context: &Context<'_>) -> Result<FrozenHead, Error>;
    /// Serve the named immutable prefix or refuse; never switches heads.
    fn page(&mut self, request: &PageRequest, context: &Context<'_>) -> Result<Page, Error>;
}
/// Caller-owned fresh World lifecycle, admission and transport deadlines.
pub trait FreshWorld {
    /// A new disposable verifier for each attempt; no record-supplied executable.
    fn create(&mut self, context: &Context<'_>) -> Result<Box<dyn World>, Error>;
}
impl<F> FreshWorld for F
where
    F: FnMut(&Context<'_>) -> Result<Box<dyn World>, Error>,
{
    fn create(&mut self, context: &Context<'_>) -> Result<Box<dyn World>, Error> {
        self(context)
    }
}

/// An immutable verification result; contains private final evidence when closed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkpoint {
    /// Must be `openswarm.replica-checkpoint.v1`.
    pub schema: String,
    /// Contiguous generation starting at one.
    pub generation: u64,
    /// Previous checkpoint's canonical bytes digest, or null for generation one.
    pub previous_sha256: Option<String>,
    /// Must be `verified-prefix-replay`.
    pub recovery: String,
    /// Frozen completed prefix.
    pub head: Head,
    /// Independently verified projection.
    pub materialized: Projection,
}
impl Checkpoint {
    pub(crate) fn frozen(&self) -> FrozenHead {
        FrozenHead { head: self.head.clone(), materialized: self.materialized.clone() }
    }
    pub(crate) fn name(&self) -> Result<String, Error> {
        Ok(format!("checkpoint-{:020}-{}.json", self.generation, digest(&canonical_bytes(self)?)))
    }
}
