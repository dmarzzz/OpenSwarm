//! openswarm-engine: the trusted core of OpenSwarm (SPEC §3.4), pure and deterministic.
//!
//! A port of the lab's arena engine (`tasks/engine.py`, `tasks/channels.py`), operation for
//! operation: budgets, rates, the `say` channels ([`channels`]), timers, frames ([`frames`]), the
//! input log and the event stream, around one world. The world's own rules sit behind the
//! [`World`] trait and come back as [`Effect`]s, data the engine checks and applies in order. The
//! world server (`openswarm-world`) drives a live engine, `openswarm-record` and the Witness replay
//! one, and `openswarm-recovery` verifies a prefix with one; this crate depends on none of them,
//! and not on the world-program transport (`openswarm-world-transport`), which is an adapter
//! behind the same trait.
//!
//! ```text
//!   caller (clock, I/O)                     engine                              world
//!   open(t) | act(t, agent, body) | close ──► log the Input ──► open? body shape? known action?
//!                                             budget? rate? ──► World::act ──► ActOutcome
//!                                             apply Effects ──► Events ──► Sinks (the caller's)
//! ```
//!
//! [`Engine::new`] takes the expanded config ([`config::expand`]) and a boxed world;
//! [`Engine::open`], [`Engine::act`] and [`Engine::close`] take the game time of the input in whole
//! milliseconds and never look at a clock. Inputs and events leave through [`Sinks`] ([`Recorder`]
//! collects them in memory; the world server writes files). [`replay()`] feeds stored inputs to a
//! fresh engine and [`compare`] names the first [`Mismatch`]. [`EchoWorld`] is the native test
//! world; [`py`] reproduces Python's number, string and `repr` forms so a refusal reads as the
//! lab's does. [`EngineError`] is the one way an engine fails to exist.
//!
//! Invariants, all visible in the source: no clock, no file, no socket, no randomness (a world
//! draws from the seed on its own side; this crate depends on serde and `openswarm-proto` only);
//! every collection that reaches an event is a `BTreeMap`, `BTreeSet` or heap, never a hash map,
//! so iteration order is fixed; an action body has at most [`MAX_BODY_KEYS`] keys and a refusal
//! costs nothing; a world key never overwrites an engine key in a view or a reply; a world failure
//! closes the game with a logged `close` input, so a replay closes at the same point. Given the
//! same config and inputs, the events and the final state are the same bytes.
//!
//! ```
//! use openswarm_engine::{EchoWorld, Engine, Recorder};
//! use serde_json::json;
//!
//! let rec = Recorder::new();
//! let mut eng = Engine::new(&json!({"task": "echo", "agents": 2, "durationS": 60}), Box::new(EchoWorld::new()), rec.sinks()).unwrap();
//! eng.open(1_000);
//! let reply = eng.act(1_500, "agent-1", &json!({"a": "ping", "x": 1}));
//! assert_eq!(reply["ok"], json!(true));
//! eng.close(2_000, "closed by the operator");
//! assert_eq!(eng.final_state()["scores"]["agent-1"], json!(1));
//! ```
#![warn(missing_docs)]

pub mod channels;
pub mod config;
mod echo;
mod engine;
pub mod frames;
pub mod py;
mod py_printable;
mod replay;
mod world;

pub use config::expand;
pub use echo::EchoWorld;
pub use engine::{
    ranks, Engine, EventSink, InputSink, Recorder, SinkError, Sinks, State, MAX_BODY_KEYS, PAGE,
    PAGE_CHARS, PAGE_MAX, PREVIEW,
};
pub use replay::{compare, event_line, replay, Mismatch, ENGINE_VERSION};
pub use world::{
    default_budget, ActOutcome, Effect, StateAnswer, Wake, World, WorldError, WorldInfo,
    WorldResult,
};

/// Why an engine could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineError {
    /// The config is malformed.
    Config(String),
    /// The world failed before the game could exist (`hello`).
    World(String),
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineError::Config(why) => write!(f, "bad config: {why}"),
            EngineError::World(why) => write!(f, "world failed: {why}"),
        }
    }
}

impl std::error::Error for EngineError {}
