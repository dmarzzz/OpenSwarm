//! openswarm-recovery: a private, single-host replica of a run's committed prefix, rebuilt from an
//! authenticated read adapter and verified through a fresh world (`src/docs/RUST_RECOVERY.md`).
//!
//! A replica follows a run it does not own: it pages the committed prefix of the inputs and events
//! through a caller-owned [`CommittedSource`], replays every input through a fresh
//! [`openswarm_engine::Engine`] over a caller-owned [`openswarm_engine::World`] ([`FreshWorld`]),
//! and accepts a [`Checkpoint`] only when the events match byte for byte. It calls
//! `openswarm-engine` for the replay and `openswarm-record` and `openswarm-proto` for canonical
//! bytes; the native composition in `openswarm` owns the source adapter, the Witness and Observer
//! authentication and guest admission, none of which live here.
//!
//! ```text
//!   source.head() ──► FrozenHead ──page(PageRequest)──► inputs, events (the committed prefix only)
//!     ──verify_prefix: a fresh Engine, exact inputs and events, explicit time──► Checkpoint
//!     ──► private storage held by descriptor (config, identity, inputs, events, pending, ready)
//!   after a crash ──Replica::restore──► verify every file and the latest checkpoint, truncate
//!     only unpublished tails
//! ```
//!
//! [`Replica::create`] makes a new private directory and never adopts or overwrites one;
//! [`Replica::restore`] verifies all metadata and the latest committed prefix before truncating
//! only unpublished tails, and a successful restore does not prove the source is reachable.
//! [`Pins`] bind the replica to one run, config and engine; [`Limits`] bound every page, file and
//! allocation; [`verify_prefix`] is the pure check; [`Head`], [`FrozenHead`], [`Page`],
//! [`PageRequest`], [`Stream`] and [`Projection`] are the adapter's shapes; [`Error`] is typed and
//! carries no record bytes.
//!
//! Trust and invariants. No record selects executable code; the crate starts no task, process,
//! socket or VM, and paths are used only to admit the directory, after which every file is reached
//! through a held descriptor. After any sync failure the replica is poisoned: drop it and restore
//! explicitly. The replica is not a source, a sequencer or an action capability, and the type
//! system says so:
//!
//! ```compile_fail
//! fn cannot_act(replica: &mut openswarm_recovery::Replica) { replica.act(0, "agent-1", &serde_json::json!({})); }
//! ```
//! ```compile_fail
//! use openswarm_recovery::{CommittedSource, Context, Replica};
//! fn cannot_head(replica: &mut Replica, ctx: &Context<'_>) { replica.head(ctx); }
//! ```
//! ```compile_fail
//! use openswarm_recovery::{CommittedSource, Context, PageRequest, Replica};
//! fn cannot_page(replica: &mut Replica, req: &PageRequest, ctx: &Context<'_>) {
//!     replica.page(req, ctx);
//! }
//! ```
//! ```compile_fail
//! use openswarm_recovery::{CommittedSource, Replica};
//! fn require_source<T: CommittedSource>() {}
//! fn cannot_forward() { require_source::<Replica>(); }
//! ```
#![warn(missing_docs)]

mod storage;
mod types;
mod verify;

use std::path::Path;

use serde_json::Value;

use storage::{Storage, CONFIG, EVENTS, IDENTITY, INPUTS, PENDING, READY};
use types::decode;

pub use types::{
    canonical_bytes, digest, Checkpoint, CommittedSource, Context, Error, Extent, FreshWorld,
    FrozenHead, Head, Limits, Page, PageRequest, Pins, Projection, Stream,
};
pub use verify::verify_prefix;

const READY_BYTES: &[u8] = b"{\"schema\":\"openswarm.replica-storage.v1\"}\n";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    Append,
    Streams,
    Pending,
    Rename,
    Directory,
    TruncateInputs,
    CheckpointRead,
    CheckpointHash,
}

/// Exclusive private storage owner. After any sync failure, drop and explicitly restore.
/// It intentionally exposes no internal Engine or source handle and no mutating source method.
pub struct Replica {
    store: Storage,
    pins: Pins,
    config: Value,
    config_raw: Vec<u8>,
    limits: Limits,
    accepted: Option<Checkpoint>,
    poisoned: bool,
    #[cfg(test)]
    fail_at: Option<Boundary>,
    #[cfg(test)]
    cancel_at: Option<Boundary>,
}
struct Loaded {
    checkpoints: Vec<Checkpoint>,
    inputs: Vec<u8>,
    events: Vec<u8>,
    pending: bool,
}
impl Replica {
    /// Create a new private directory; never adopt or overwrite an existing one.
    /// `config_raw` must be canonical JSON plus LF and match the caller's configuration pin.
    pub fn create(
        path: &Path,
        pins: Pins,
        config_raw: &[u8],
        limits: Limits,
    ) -> Result<Self, Error> {
        let limits = limits.validate()?;
        let config = Self::config(&pins, config_raw, limits)?;
        let store = Storage::create(path, limits)?;
        store.create_file(CONFIG, config_raw)?;
        store.create_file(IDENTITY, &canonical_bytes(&pins)?)?;
        store.create_file(INPUTS, b"")?;
        store.create_file(EVENTS, b"")?;
        store.sync_dir()?;
        store.create_file(READY, READY_BYTES)?;
        store.sync_dir()?;
        Ok(Self {
            store,
            pins,
            config,
            config_raw: config_raw.to_vec(),
            limits,
            accepted: None,
            poisoned: false,
            #[cfg(test)]
            fail_at: None,
            #[cfg(test)]
            cancel_at: None,
        })
    }

    /// Verify all metadata and the latest committed prefix before truncating only unpublished
    /// tails. No source connection is made; a successful restore does not prove source
    /// availability.
    pub fn restore(
        path: &Path,
        pins: Pins,
        config_raw: &[u8],
        limits: Limits,
        fresh: &mut dyn FreshWorld,
        context: &Context<'_>,
    ) -> Result<Self, Error> {
        let mut replica = Self::open(path, pins, config_raw, limits)?;
        replica.recover(fresh, context)?;
        Ok(replica)
    }

    fn open(path: &Path, pins: Pins, config_raw: &[u8], limits: Limits) -> Result<Self, Error> {
        let limits = limits.validate()?;
        let config = Self::config(&pins, config_raw, limits)?;
        let store = Storage::open(path, limits)?;
        Ok(Self {
            store,
            pins,
            config,
            config_raw: config_raw.to_vec(),
            limits,
            accepted: None,
            poisoned: false,
            #[cfg(test)]
            fail_at: None,
            #[cfg(test)]
            cancel_at: None,
        })
    }

    fn config(pins: &Pins, raw: &[u8], limits: Limits) -> Result<Value, Error> {
        pins.validate()?;
        if raw.len() as u64 > limits.config_bytes {
            return Err(Error::Bounds);
        }
        if digest(raw) != pins.config_sha256 {
            return Err(Error::Identity);
        }
        let value: Value = decode(raw)?;
        if !value.is_object() {
            return Err(Error::Format);
        }
        Ok(value)
    }

    /// Last verified immutable checkpoint, or none for generation-zero storage.
    pub fn checkpoint(&self) -> Option<&Checkpoint> {
        self.accepted.as_ref()
    }

    /// Whether explicit drop/restore is required before another sync.
    pub fn poisoned(&self) -> bool {
        self.poisoned
    }

    /// Fetch one frozen committed prefix and publish only after exact replay and durability
    /// barriers. A failure (including cancellation) poisons this handle. It never automatically
    /// retries.
    pub fn sync(
        &mut self,
        source: &mut dyn CommittedSource,
        fresh: &mut dyn FreshWorld,
        context: &Context<'_>,
    ) -> Result<Checkpoint, Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let result = self.sync_inner(source, fresh, context);
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    fn sync_inner(
        &mut self,
        source: &mut dyn CommittedSource,
        fresh: &mut dyn FreshWorld,
        context: &Context<'_>,
    ) -> Result<Checkpoint, Error> {
        context.check()?;
        let loaded = self.load(context)?;
        if loaded.checkpoints.last() != self.accepted.as_ref() || loaded.pending {
            return Err(Error::Storage);
        }
        let (old_i, old_e) =
            self.accepted.as_ref().map_or((0, 0), |c| (c.head.inputs.bytes, c.head.events.bytes));
        if loaded.inputs.len() as u64 != old_i || loaded.events.len() as u64 != old_e {
            return Err(Error::Storage);
        }
        context.check()?;
        let frozen = source.head(context)?;
        context.check()?;
        frozen.validate(&self.pins, self.limits)?;
        if let Some(old) = &self.accepted {
            Self::progress(&old.head, &frozen.head)?;
        }
        let head_hash = frozen.head.sha256()?;
        for (stream, name, offset, extent) in [
            (Stream::Inputs, INPUTS, old_i, &frozen.head.inputs),
            (Stream::Events, EVENTS, old_e, &frozen.head.events),
        ] {
            let mut offset = offset;
            while offset < extent.bytes {
                context.check()?;
                let request = PageRequest {
                    source_id: self.pins.source_id.clone(),
                    head_sha256: head_hash.clone(),
                    stream,
                    offset,
                    max_bytes: self.limits.page_bytes.min(extent.bytes - offset),
                };
                let page = source.page(&request, context)?;
                context.check()?;
                if page.source_id != request.source_id ||
                    page.head_sha256 != request.head_sha256 ||
                    page.stream != stream ||
                    page.offset != offset ||
                    page.data.is_empty() ||
                    page.data.len() as u64 > request.max_bytes ||
                    page.next > extent.bytes ||
                    offset.checked_add(page.data.len() as u64) != Some(page.next)
                {
                    return Err(Error::Format);
                }
                verify::frames(&page.data, self.limits)?;
                self.store.append(name, offset, &page.data)?;
                context.check()?;
                self.hit(Boundary::Append, context)?;
                offset = page.next;
            }
        }
        context.check()?;
        self.store.sync_file(INPUTS)?;
        context.check()?;
        self.store.sync_file(EVENTS)?;
        context.check()?;
        self.hit(Boundary::Streams, context)?;
        let input_raw = self.store.read(INPUTS, self.limits.disk_bytes)?;
        context.check()?;
        let event_raw = self.store.read(EVENTS, self.limits.disk_bytes)?;
        verify_prefix(&self.config, &frozen, &input_raw, &event_raw, fresh, context, self.limits)?;
        if let Some(old) = &self.accepted &&
            old.frozen() == frozen
        {
            return Ok(old.clone());
        }
        let generation = self.accepted.as_ref().map_or(1, |c| c.generation + 1);
        if generation > self.limits.checkpoints {
            return Err(Error::Bounds);
        }
        let previous_sha256 =
            self.accepted.as_ref().map(|c| canonical_bytes(c).map(|b| digest(&b))).transpose()?;
        let checkpoint = Checkpoint {
            schema: "openswarm.replica-checkpoint.v1".into(),
            generation,
            previous_sha256,
            recovery: "verified-prefix-replay".into(),
            head: frozen.head,
            materialized: frozen.materialized,
        };
        let raw = canonical_bytes(&checkpoint)?;
        if raw.len() as u64 > self.limits.checkpoint_bytes {
            return Err(Error::Bounds);
        }
        context.check()?;
        self.store.create_file(PENDING, &raw)?;
        context.check()?;
        self.hit(Boundary::Pending, context)?;
        self.store.rename_pending(&checkpoint.name()?)?;
        // After rename, even cancellation cannot assert that publication did not happen.
        // Keep the handle poisoned on any failure; explicit restore determines the survivor.
        (|| {
            self.hit(Boundary::Rename, context)?;
            self.store.sync_dir()?;
            self.hit(Boundary::Directory, context)
        })()
        .map_err(|_| Error::UncertainPublication)?;
        self.accepted = Some(checkpoint.clone());
        Ok(checkpoint)
    }

    fn progress(old: &Head, next: &Head) -> Result<(), Error> {
        if next.through_t < old.through_t ||
            next.inputs.bytes < old.inputs.bytes ||
            next.inputs.count < old.inputs.count ||
            next.events.bytes < old.events.bytes ||
            next.events.count < old.events.count
        {
            return Err(Error::Replay);
        }
        if (next.inputs.bytes == old.inputs.bytes && next.inputs != old.inputs) ||
            (next.events.bytes == old.events.bytes && next.events != old.events)
        {
            return Err(Error::Replay);
        }
        Ok(())
    }

    fn load(&self, context: &Context<'_>) -> Result<Loaded, Error> {
        context.check()?;
        let entries = self.store.entries()?;
        for name in [CONFIG, IDENTITY, INPUTS, EVENTS, READY, ".replica.lock"] {
            if !entries.iter().any(|(n, _)| n == name) {
                return Err(Error::Storage);
            }
        }
        if self.store.read(CONFIG, self.limits.config_bytes)? != self.config_raw ||
            self.store.read(IDENTITY, 1024)? != canonical_bytes(&self.pins)?
        {
            return Err(Error::Identity);
        }
        if self.store.read(READY, 128)? != READY_BYTES {
            return Err(Error::Format);
        }
        let mut checkpoints: Vec<Checkpoint> = Vec::new();
        let mut pending = false;
        let mut previous = None;
        for (name, size) in entries {
            context.check()?;
            if name == PENDING {
                if size > self.limits.checkpoint_bytes {
                    return Err(Error::Bounds);
                }
                pending = true;
                continue;
            }
            if Storage::fixed(&name) {
                continue;
            }
            if checkpoints.len() as u64 >= self.limits.checkpoints {
                return Err(Error::Bounds);
            }
            if !name.starts_with("checkpoint-") {
                return Err(Error::Storage);
            }
            let raw = self.store.read(&name, self.limits.checkpoint_bytes)?;
            self.hit(Boundary::CheckpointRead, context)?;
            let cp: Checkpoint = decode(&raw)?;
            if cp.schema != "openswarm.replica-checkpoint.v1" ||
                cp.recovery != "verified-prefix-replay" ||
                cp.generation != checkpoints.len() as u64 + 1 ||
                cp.previous_sha256 != previous ||
                cp.name()? != name
            {
                return Err(Error::Format);
            }
            cp.frozen().validate(&self.pins, self.limits)?;
            if let Some(old) = checkpoints.last() {
                Self::progress(&old.head, &cp.head)?;
            }
            previous = Some(digest(&raw));
            checkpoints.push(cp);
        }
        context.check()?;
        let inputs = self.store.read(INPUTS, self.limits.disk_bytes)?;
        context.check()?;
        let events = self.store.read(EVENTS, self.limits.disk_bytes)?;
        for cp in &checkpoints {
            for (raw, extent) in [(&inputs, &cp.head.inputs), (&events, &cp.head.events)] {
                context.check()?;
                let prefix = raw
                    .get(..usize::try_from(extent.bytes).map_err(|_| Error::Bounds)?)
                    .ok_or(Error::Storage)?;
                if digest(prefix) != extent.sha256 {
                    return Err(Error::Replay);
                }
                self.hit(Boundary::CheckpointHash, context)?;
            }
        }
        Ok(Loaded { checkpoints, inputs, events, pending })
    }

    fn recover(&mut self, fresh: &mut dyn FreshWorld, context: &Context<'_>) -> Result<(), Error> {
        context.check()?;
        let loaded = self.load(context)?;
        let (inputs, events) = if let Some(cp) = loaded.checkpoints.last() {
            let i = usize::try_from(cp.head.inputs.bytes).map_err(|_| Error::Bounds)?;
            let e = usize::try_from(cp.head.events.bytes).map_err(|_| Error::Bounds)?;
            verify_prefix(
                &self.config,
                &cp.frozen(),
                &loaded.inputs[..i],
                &loaded.events[..e],
                fresh,
                context,
                self.limits,
            )?;
            (cp.head.inputs.bytes, cp.head.events.bytes)
        } else {
            (0, 0)
        };
        // No destructive operation is reached until every committed byte has passed verification.
        context.check()?;
        self.store.truncate(INPUTS, inputs)?;
        context.check()?;
        self.hit(Boundary::TruncateInputs, context)?;
        self.store.truncate(EVENTS, events)?;
        context.check()?;
        if loaded.pending {
            self.store.remove_pending()?;
        }
        self.store.sync_dir()?;
        context.check()?;
        self.accepted = loaded.checkpoints.last().cloned();
        Ok(())
    }

    fn hit(&self, boundary: Boundary, context: &Context<'_>) -> Result<(), Error> {
        #[cfg(test)]
        if self.cancel_at == Some(boundary) {
            context.cancelled.store(true, std::sync::atomic::Ordering::Release);
        }
        #[cfg(test)]
        if self.fail_at == Some(boundary) {
            return Err(Error::Durability {
                operation: "injected barrier",
                source: std::io::Error::other("injected"),
            });
        }
        let _ = boundary;
        context.check()
    }
}

#[cfg(test)]
mod tests;
