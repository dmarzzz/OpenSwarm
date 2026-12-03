//! openswarm-world-transport: the world protocol (SPEC §4.3) as a line carrier for a world program
//! that implements [`openswarm_engine::World`].
//!
//! One JSON request line out and one answer line back per engine call. [`LineWorld`] is the world
//! the engine sees; a [`Carrier`] moves the lines: [`ProcessCarrier`] over a child process's stdin
//! and stdout ([`ProgramWorld`] is that pair, used by the development profile, `openswarm play`
//! and `openswarm replay`) or [`StreamCarrier`] over a connected `UnixStream` (the registered
//! world slot of a guest world, which `openswarm-world-guest` wraps). The world server, the
//! record's replay and the Witness all host worlds through this crate; the engine does not depend
//! on it.
//!
//! ```text
//!   engine ──World::act──► LineWorld ──{"id","op","t",...}\n──► carrier ──► program
//!          ◄──(result, effects)── validate ◄──{"id","ok",...}\n── reader thread ◄──┘
//! ```
//!
//! The engine stays synchronous: a call writes one line and blocks on one answer with a deadline
//! ([`ProgramOptions`]: `call_ms` and `init_ms` for `hello`, defaulting to
//! [`openswarm_proto::world_limits::CALL_MS`] and [`openswarm_proto::world_limits::INIT_MS`]). A
//! reader thread feeds a channel and a writer thread keeps a program that stops reading from
//! blocking the engine. A [`CallHook`] sees every request and answer, which is how the Witness
//! round-trip of a guest world is added without this crate knowing the Witness. Every carrier
//! failure is a [`CarrierError`]; a [`Line`] is one thing read.
//!
//! Nothing the program says is trusted. Every answer is checked before the engine sees it: the
//! `id` matches, the line is one JSON object under [`openswarm_proto::world_limits::MAX_ANSWER`]
//! bytes, a read-only op carries no effects, at most [`MAX_EFFECTS`] effects each within
//! [`openswarm_proto::world_limits`], at most [`MAX_WAKE`] wake pairs on topics from
//! [`openswarm_proto::TOPICS`], no event kind in [`RESERVED_KINDS`], a stub move under
//! [`MAX_STUB`] bytes, scores whole and in range, a `state` answer in shape ([`state_of`]). A diff
//! an accepted `act` carries ([`diff_of`]) is kept for the record and never trusted by the game.
//! Any violation, a late answer, a wrong `id` or a dead program fails the world: the carrier is
//! closed and the engine closes the game with `world failed: <why>`. Running a program here is not
//! isolation; the caller applies the policy for trusted built-in worlds and untrusted bundles.
//!
//! Live stream worlds optionally accept [`observe::RpcObserver`] through
//! [`LineWorld::with_rpc_observer`]. The caller owns its bounded typed queue; no diagnostics
//! worker or serializer is created. Relative timings include the authoritative hook waits,
//! actual stream write acknowledgment, receive and envelope/effect validation. Hook failures
//! still fail the world. Queue loss does not. These timings exclude GuestSlot acceptance,
//! operation-specific result validation and replay, and carry no absolute clock mapping.
#![warn(missing_docs)]

pub mod observe;
mod program;

pub use program::{
    diff_of, state_of, CallHook, Carrier, CarrierError, Line, LineWorld, ProcessCarrier,
    ProgramOptions, ProgramWorld, StreamCarrier, MAX_DIFF, MAX_EFFECTS, MAX_STUB, MAX_WAKE,
    RESERVED_KINDS,
};
